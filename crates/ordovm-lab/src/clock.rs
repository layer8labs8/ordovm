//! The clock of a machine stands still while this computer sleeps. Afterwards it is set again.

use ordovm_ai::{AgentRuntime, SharedRuntime};
use std::time::{Duration, SystemTime};

const LOOK_EVERY: Duration = Duration::from_secs(2);
/// More than a busy computer lets a thread wait.
const SLEPT: Duration = Duration::from_secs(5);

/// Keep the clock of a machine right in the background, until `runtime` has none any more.
pub(crate) fn keep_right(runtime: impl Fn() -> Option<SharedRuntime> + Send + 'static) {
    std::thread::spawn(move || {
        let mut before = SystemTime::now();
        loop {
            std::thread::sleep(LOOK_EVERY);
            let Some(mut runtime) = runtime() else { return };
            let now = SystemTime::now();
            if jumped(before, now) {
                let result = runtime.exec("sh", &["-c".into(), ordovm_vmm::set_clock_command()], 5_000);
                match result {
                    Ok((0, ..)) => tracing::info!("this computer slept; the clock of the machine is set again"),
                    // Without an agent a system asks a time server, if it wants to.
                    other => tracing::info!("this computer slept; the clock of the machine is not set: {other:?}"),
                }
            }
            before = now;
        }
    });
}

/// Whether more has happened to the time than that this thread waited.
fn jumped(before: SystemTime, now: SystemTime) -> bool {
    now.duration_since(before).map_or(true, |passed| passed > LOOK_EVERY + SLEPT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sleep_is_told_from_a_wait() {
        let before = SystemTime::now();
        assert!(!jumped(before, before + LOOK_EVERY));
        assert!(!jumped(before, before + Duration::from_secs(4)));
        assert!(jumped(before, before + Duration::from_secs(60)));
        // Somebody has set the clock of this computer back.
        assert!(jumped(before, before - Duration::from_secs(60)));
    }
}
