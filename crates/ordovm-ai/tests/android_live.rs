//! Live end-to-end test: boot Android, drive it through the agent API, reset it.
//!
//! Needs a built Android kernel and disk, so it only runs when these are set (otherwise it
//! prints a note and passes):
//!
//! - `ORDOVM_ANDROID_KERNEL`: Android guest kernel (`ordovm android build-kernel`)
//! - `ORDOVM_ANDROID_DISK`: Android system disk (`ordovm android build-disk`)
//! - `ORDOVM_ANDROID_IMAGE`: pulled OCI image directory (for the container entrypoint)
//! - `ORDOVM_GUESTD`: Linux build of `ordovm-guestd` copied into the 9P share
//! - `ORDOVM_ANDROID_SHARE` (optional): host share directory, defaults to a temp dir

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use ordovm_ai::{AgentRuntime, LiveAgentSession};
use ordovm_android::boot::{boot_android_ready, AndroidBootOptions};
use base64::Engine as _;
use ordovm_dev::virtio::gpu::{decode_png, ScreenshotFormat};
use ordovm_image::oci::PulledImage;
use ordovm_proto::AgentAction;

const ADB_PORT: u16 = 15555;

fn env_path(name: &str) -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os(name)?);
    p.exists().then_some(p)
}

/// Send an adb `CNXN` packet and return the command word of the reply.
fn adb_handshake(port: u16) -> std::io::Result<[u8; 4]> {
    let payload = b"host::\0";
    let cmd = u32::from_le_bytes(*b"CNXN");
    let checksum: u32 = payload.iter().map(|&b| b as u32).sum();
    let mut packet = Vec::with_capacity(24 + payload.len());
    for word in [cmd, 0x0100_0000, 256 * 1024, payload.len() as u32, checksum, !cmd] {
        packet.extend_from_slice(&word.to_le_bytes());
    }
    packet.extend_from_slice(payload);

    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.write_all(&packet)?;
    let mut header = [0u8; 24];
    stream.read_exact(&mut header)?;
    Ok([header[0], header[1], header[2], header[3]])
}

fn shell(session: &mut LiveAgentSession, command: &str) -> (i32, String) {
    let (code, out, err) = session
        .exec("sh", &["-c".to_string(), command.to_string()], 30_000)
        .expect("guest exec");
    (code, format!("{out}{err}"))
}

#[test]
fn android_boots_and_is_driven_through_the_agent_api() {
    let (Some(kernel), Some(disk), Some(image), Some(guestd)) = (
        env_path("ORDOVM_ANDROID_KERNEL"),
        env_path("ORDOVM_ANDROID_DISK"),
        env_path("ORDOVM_ANDROID_IMAGE"),
        env_path("ORDOVM_GUESTD"),
    ) else {
        eprintln!("android live test not run: ORDOVM_ANDROID_* / ORDOVM_GUESTD not set");
        return;
    };
    let share = std::env::var_os("ORDOVM_ANDROID_SHARE")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("ordovm-android-live-share"));

    let entrypoint = PulledImage::open(&image)
        .and_then(|img| img.entrypoint())
        .expect("read OCI entrypoint");
    let mut opts = AndroidBootOptions::new(kernel, disk, entrypoint);
    opts.timeout = Duration::from_secs(180);
    opts.share_dir = Some(share.clone());
    opts.guestd = Some(guestd);
    opts.adb_port = Some(ADB_PORT);

    let (vm, ready) = boot_android_ready(&opts).expect("Android boots to sys.boot_completed");
    eprintln!(
        "agent after {} ms, boot_completed after {} ms",
        ready.agent_ms, ready.boot_completed_ms
    );
    let mut session = LiveAgentSession::new_android(vm, true)
        .expect("agent session")
        .with_share(share, ordovm_proto::ANDROID_SHARE);

    // Networking: netd must have installed a default route for eth0.
    let (_, route) = shell(&mut session, "ip route get 10.0.2.2");
    assert!(route.contains("dev eth0"), "no route to the gateway: {route}");
    let (code, ping) = shell(&mut session, "ping -c 1 -W 3 10.0.2.2");
    assert_eq!(code, 0, "gateway not reachable: {ping}");

    // adb over the host port forward.
    let reply = adb_handshake(ADB_PORT).expect("adb handshake over the port forward");
    assert!(
        &reply == b"CNXN" || &reply == b"AUTH",
        "unexpected adb reply {:?}",
        String::from_utf8_lossy(&reply)
    );

    // Screen: the home screen is already drawn when the boot is reported ready.
    let shot = session.screenshot(ScreenshotFormat::Png, None).expect("screenshot");
    assert_eq!((shot.width, shot.height), (720, 1280));
    assert!(lit_pixel_share(&shot) > 0.05, "screen is still dark after boot");

    // UI tree on the launcher.
    let tree = session.ui_tree().expect("UI tree");
    assert_eq!(tree.package.as_deref(), Some("com.android.launcher3"));
    assert!(!tree.nodes.is_empty());

    // Launch Settings and find it in the UI tree.
    session
        .act(AgentAction::Launch {
            package: "com.android.settings".into(),
            activity: Some(".Settings".into()),
        })
        .expect("launch Settings");
    let mut settings = None;
    for _ in 0..10 {
        std::thread::sleep(Duration::from_secs(1));
        let tree = session.ui_tree().expect("UI tree");
        if tree.package.as_deref() == Some("com.android.settings") {
            settings = Some(tree);
            break;
        }
    }
    let settings = settings.expect("Settings in the foreground");
    let prompt = settings.to_compact_prompt();
    assert!(prompt.contains("Network"), "Settings tree: {prompt}");

    // Reset returns to the boot snapshot: launcher in front again, UI tools still work.
    session.reset().expect("reset");
    std::thread::sleep(Duration::from_secs(2));
    let tree = session.ui_tree().expect("UI tree after reset");
    assert_eq!(tree.package.as_deref(), Some("com.android.launcher3"));
    let (_, crashes) = shell(&mut session, "logcat -d -b crash | grep -c 'Abort message' || true");
    assert_eq!(crashes.trim(), "0", "native crashes after reset");
    let shot = session.screenshot(ScreenshotFormat::Png, None).expect("screenshot after reset");
    assert_eq!((shot.width, shot.height), (720, 1280));
    assert!(lit_pixel_share(&shot) > 0.05, "screen is dark after reset");
    if let Some(out) = std::env::var_os("ORDOVM_LIVE_SCREENSHOT") {
        std::fs::write(out, base64::engine::general_purpose::STANDARD.decode(&shot.base64_data).unwrap())
            .expect("write screenshot");
    }
}

/// Share of pixels that are not near-black in a PNG screenshot.
fn lit_pixel_share(shot: &ordovm_ai::ScreenshotResult) -> f64 {
    let png = base64::engine::general_purpose::STANDARD
        .decode(&shot.base64_data)
        .expect("screenshot base64");
    let (_, _, rgba) = decode_png(&png).expect("screenshot PNG");
    let pixels = rgba.len() / 4;
    let lit = rgba
        .chunks_exact(4)
        .filter(|p| p[0] as u32 + p[1] as u32 + p[2] as u32 > 48)
        .count();
    lit as f64 / pixels.max(1) as f64
}
