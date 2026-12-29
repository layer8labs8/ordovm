//! Plays the sound of a virtual machine on this computer.
//!
//! The guest expects a sound card to begin at once and to be as steady as a clock, while the
//! speaker of this computer may take a tenth of a second or more to begin. So the clock is kept
//! here, and the speaker follows it from as far behind as it was at its beginning.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// What the speaker is to do.
pub enum Order {
    Open { rate: u32, channels: u8 },
    /// Signed 16 bit samples for after those that came before.
    Play { sound: Vec<u8>, clock: Arc<Clock> },
    /// What is there is held back until now.
    Start,
    /// What is not over yet is held back again.
    Stop,
    Close,
}

/// How far the guest may believe its sound to be.
#[derive(Default)]
pub struct Clock {
    /// Pieces that are over.
    pub heard: AtomicU64,
    /// How many bytes the speaker is behind.
    pub behind: AtomicU32,
}

/// How often a speaker that plays is asked how far it is.
const TICK: Duration = Duration::from_millis(5);
/// The speaker may fall behind the clock by this much more than at its beginning.
const SLACK: Duration = Duration::from_millis(100);
/// A speaker that has not begun after so much sound is not going to.
const PATIENCE: Duration = Duration::from_secs(3);
/// Speakers that are open at the same time: one that plays and those that finish.
const SPEAKERS: usize = 4;

/// Where the sound goes, and goes on until this is dropped.
trait Output {
    fn play(&mut self, sound: Vec<u8>);
    /// How many pieces have been played since the last call.
    fn played(&mut self) -> usize;
}

type Open = fn(u32, u8) -> Option<Box<dyn Output>>;

/// Starts the thread of a speaker, which ends with its orders. `wake` is called when something
/// was heard.
pub fn start(wake: impl Fn() + Send + 'static) -> Sender<Order> {
    let (orders, inbox) = mpsc::channel();
    let thread = std::thread::Builder::new().name("sound-clock".into());
    if let Err(e) = thread.spawn(move || run(&inbox, open, &wake)) {
        tracing::warn!("no sound: {e}");
    }
    orders
}

fn open(_rate: u32, _channels: u8) -> Option<Box<dyn Output>> {
    #[cfg(windows)]
    match windows::Speaker::open(_rate, _channels) {
        Ok(speaker) => return Some(Box::new(speaker)),
        Err(e) => tracing::warn!("no sound: waveOutOpen says {e}"),
    }
    None
}

/// A speaker with a thread of its own, because it may take its time. What it has got by the time
/// this is dropped is played to its end, unless it is cut.
struct Speaker {
    pieces: Sender<Vec<u8>>,
    played: Arc<AtomicUsize>,
    cut: Arc<AtomicBool>,
}

impl Speaker {
    fn new(open: Open, rate: u32, channels: u8, count: &Arc<AtomicUsize>) -> Option<Self> {
        if count.load(Ordering::Acquire) >= SPEAKERS {
            return None;
        }
        count.fetch_add(1, Ordering::AcqRel);
        let (pieces, inbox) = mpsc::channel();
        let speaker = Self { pieces, played: Arc::default(), cut: Arc::default() };
        let (played, cut, counted) = (speaker.played.clone(), speaker.cut.clone(), count.clone());
        let thread = std::thread::Builder::new().name("speaker".into()).spawn(move || {
            if let Some(mut output) = open(rate, channels) {
                play(&inbox, output.as_mut(), &played, &cut);
            }
            counted.fetch_sub(1, Ordering::AcqRel);
        });
        if thread.is_err() {
            count.fetch_sub(1, Ordering::AcqRel);
        }
        thread.is_ok().then_some(speaker)
    }
}

fn play(inbox: &Receiver<Vec<u8>>, output: &mut dyn Output, played: &AtomicUsize, cut: &AtomicBool) {
    let (mut waiting, mut more) = (0, true);
    while more || waiting > 0 {
        let piece = match (more, waiting) {
            (true, 0) => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            (true, _) => inbox.recv_timeout(TICK),
            (false, _) => {
                std::thread::sleep(TICK);
                Err(RecvTimeoutError::Timeout)
            }
        };
        if cut.load(Ordering::Acquire) {
            return;
        }
        match piece {
            Ok(sound) => {
                output.play(sound);
                waiting += 1;
            }
            Err(e) => more &= e == RecvTimeoutError::Timeout,
        }
        let done = output.played().min(waiting);
        waiting -= done;
        played.fetch_add(done, Ordering::Release);
    }
}

/// Sound between its opening and its closing.
struct Session {
    rate: u32,
    channels: u8,
    /// Pieces that are not over for the guest.
    waiting: VecDeque<(Vec<u8>, Arc<Clock>)>,
    /// When the piece before `waiting` was over; nothing before the start.
    clock: Option<Instant>,
    /// When the guest was told last.
    told: Instant,
    speaker: Option<Speaker>,
    /// How long the pieces are that were over for the guest since the start...
    over: Duration,
    /// ... and those that the speaker is done with, and the lengths of the others it has got.
    played: Duration,
    unplayed: VecDeque<Duration>,
    /// How far the speaker may be behind; known once it has begun.
    allowed: Option<Duration>,
}

impl Session {
    fn new(rate: u32, channels: u8) -> Self {
        let (over, played) = (Duration::ZERO, Duration::ZERO);
        let (waiting, unplayed) = (VecDeque::new(), VecDeque::new());
        Self { rate, channels, waiting, clock: None, told: Instant::now(), speaker: None, over, played, unplayed, allowed: None }
    }

    fn bytes_per_second(&self) -> f64 {
        f64::from(self.rate) * f64::from(self.channels) * 2.0
    }

    fn length(&self, sound: &[u8]) -> Duration {
        Duration::from_secs_f64(sound.len() as f64 / self.bytes_per_second())
    }

    fn to_speaker(&mut self, sound: Vec<u8>) {
        let length = self.length(&sound);
        match &self.speaker {
            Some(speaker) if speaker.pieces.send(sound).is_ok() => self.unplayed.push_back(length),
            // This computer has none; time goes on all the same.
            _ => (self.speaker, self.unplayed) = (None, VecDeque::new()),
        }
    }

    fn add(&mut self, sound: Vec<u8>, clock: Arc<Clock>) {
        if let Some(over) = &mut self.clock {
            if self.waiting.is_empty() {
                *over = (*over).max(Instant::now());
            }
            self.to_speaker(sound.clone());
        }
        self.waiting.push_back((sound, clock));
    }

    fn start(&mut self, open: Open, count: &Arc<AtomicUsize>) {
        self.stop();
        self.speaker = Speaker::new(open, self.rate, self.channels, count);
        self.clock = Some(Instant::now());
        for sound in self.waiting.iter().map(|(sound, _)| sound.clone()).collect::<Vec<_>>() {
            self.to_speaker(sound);
        }
    }

    fn stop(&mut self) {
        // Without anything that waits it is the end, which is to be heard.
        if let Some(speaker) = self.speaker.take().filter(|_| !self.waiting.is_empty()) {
            speaker.cut.store(true, Ordering::Release);
        }
        let waiting = std::mem::take(&mut self.waiting);
        *self = Self::new(self.rate, self.channels);
        self.waiting = waiting;
    }

    /// Tells the guest which pieces are over. `true` if there were any.
    fn go_on(&mut self) -> bool {
        if let Some(speaker) = &self.speaker {
            let done = speaker.played.swap(0, Ordering::AcqRel).min(self.unplayed.len());
            self.played += self.unplayed.drain(..done).sum::<Duration>();
            if self.played.is_zero() && self.over > PATIENCE {
                tracing::warn!("the speaker does not begin");
                speaker.cut.store(true, Ordering::Release);
                (self.speaker, self.unplayed) = (None, VecDeque::new());
            }
        }
        let mut any = false;
        while let (Some(clock), Some((sound, _))) = (self.clock, self.waiting.front()) {
            let (now, over) = (Instant::now(), self.over + self.length(sound));
            let length = over - self.over;
            let behind = over.saturating_sub(self.played);
            if self.allowed.is_none() && !self.played.is_zero() {
                self.allowed = Some(behind + SLACK);
            }
            let mut end = clock + length;
            if self.speaker.is_some() && !self.played.is_zero() {
                if behind.is_zero() {
                    // The clock of the speaker is faster.
                    end = end.min(now);
                } else if self.allowed.is_some_and(|allowed| behind > allowed) {
                    // It is slower.
                    self.clock = Some(clock.max(now - length));
                    break;
                }
            }
            // What is late comes faster, but not all at once.
            if end > now || self.told + length / 2 > now {
                break;
            }
            (self.clock, self.over, self.told) = (Some(end.max(now - length)), over, now);
            if let Some((_, clock)) = self.waiting.pop_front() {
                let behind = if self.speaker.is_some() { behind.as_secs_f64() } else { 0.0 };
                clock.behind.store((behind * self.bytes_per_second()) as u32, Ordering::Release);
                clock.heard.fetch_add(1, Ordering::Release);
            }
            any = true;
        }
        any
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(speaker) = self.speaker.take().filter(|_| !self.waiting.is_empty()) {
            speaker.cut.store(true, Ordering::Release);
        }
    }
}

fn run(inbox: &Receiver<Order>, open: Open, wake: &dyn Fn()) {
    let mut session: Option<Session> = None;
    let count = Arc::new(AtomicUsize::new(0));
    loop {
        let busy = session.as_ref().is_some_and(|s| s.clock.is_some() && !s.waiting.is_empty());
        let order = match busy {
            false => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            true => inbox.recv_timeout(TICK),
        };
        match (order, &mut session) {
            (Ok(Order::Open { rate, channels }), _) => session = Some(Session::new(rate, channels)),
            (Ok(Order::Close), _) => session = None,
            (Ok(Order::Play { sound, clock }), Some(session)) => session.add(sound, clock),
            (Ok(Order::Start), Some(session)) => session.start(open, &count),
            (Ok(Order::Stop), Some(session)) => session.stop(),
            (Ok(_), None) | (Err(RecvTimeoutError::Timeout), _) => {}
            (Err(RecvTimeoutError::Disconnected), _) => return,
        }
        if session.as_mut().is_some_and(Session::go_on) {
            wake();
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::collections::VecDeque;
    use std::ffi::c_void;

    use super::Output;

    #[repr(C, packed(1))]
    struct WaveFormat {
        tag: u16,
        channels: u16,
        rate: u32,
        bytes_per_second: u32,
        block: u16,
        bits: u16,
        extra: u16,
    }

    /// `WAVEHDR`
    #[repr(C)]
    struct Header {
        data: *mut u8,
        length: u32,
        recorded: u32,
        user: usize,
        flags: u32,
        loops: u32,
        next: *mut Header,
        reserved: usize,
    }

    const WAVE_FORMAT_PCM: u16 = 1;
    /// Whatever is the default device, also after it has changed.
    const WAVE_MAPPER: u32 = u32::MAX;
    const WHDR_DONE: u32 = 1;
    const HEADER: u32 = size_of::<Header>() as u32;

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn waveOutOpen(out: *mut *mut c_void, device: u32, format: *const WaveFormat, callback: usize, instance: usize, flags: u32) -> u32;
        fn waveOutClose(out: *mut c_void) -> u32;
        fn waveOutReset(out: *mut c_void) -> u32;
        fn waveOutPrepareHeader(out: *mut c_void, header: *mut Header, size: u32) -> u32;
        fn waveOutUnprepareHeader(out: *mut c_void, header: *mut Header, size: u32) -> u32;
        fn waveOutWrite(out: *mut c_void, header: *mut Header, size: u32) -> u32;
    }

    /// Sound that Windows reads until it sets the flag in the header.
    struct Piece {
        header: *mut Header,
        _sound: Vec<u8>,
        accepted: bool,
    }

    pub struct Speaker {
        out: *mut c_void,
        pieces: VecDeque<Piece>,
    }

    impl Speaker {
        pub fn open(rate: u32, channels: u8) -> Result<Self, u32> {
            let block = u16::from(channels) * 2;
            let format = WaveFormat {
                tag: WAVE_FORMAT_PCM,
                channels: channels.into(),
                rate,
                bytes_per_second: rate * u32::from(block),
                block,
                bits: 16,
                extra: 0,
            };
            let mut out = std::ptr::null_mut();
            // SAFETY: both pointers are valid for the call, and no callback is asked for.
            match unsafe { waveOutOpen(&mut out, WAVE_MAPPER, &format, 0, 0, 0) } {
                0 => Ok(Self { out, pieces: VecDeque::new() }),
                error => Err(error),
            }
        }

        fn drop_first(&mut self) {
            let Some(piece) = self.pieces.pop_front() else { return };
            // SAFETY: Windows is done with the header, which came from `Box::into_raw`.
            unsafe {
                if piece.accepted {
                    waveOutUnprepareHeader(self.out, piece.header, HEADER);
                }
                drop(Box::from_raw(piece.header));
            }
        }
    }

    impl Output for Speaker {
        fn play(&mut self, mut sound: Vec<u8>) {
            let header = Box::into_raw(Box::new(Header {
                data: sound.as_mut_ptr(),
                length: sound.len() as u32,
                recorded: 0,
                user: 0,
                flags: 0,
                loops: 0,
                next: std::ptr::null_mut(),
                reserved: 0,
            }));
            // SAFETY: the header and the sound stay where they are until `drop_first`.
            let accepted = unsafe {
                waveOutPrepareHeader(self.out, header, HEADER) == 0 && waveOutWrite(self.out, header, HEADER) == 0
            };
            self.pieces.push_back(Piece { header, _sound: sound, accepted });
        }

        fn played(&mut self) -> usize {
            let mut played = 0;
            while let Some(piece) = self.pieces.front() {
                // SAFETY: the header is valid; Windows may be writing the flags right now.
                let flags = unsafe { std::ptr::read_volatile(&raw const (*piece.header).flags) };
                if piece.accepted && flags & WHDR_DONE == 0 {
                    break;
                }
                self.drop_first();
                played += 1;
            }
            played
        }
    }

    impl Drop for Speaker {
        fn drop(&mut self) {
            // SAFETY: `out` is open. Afterwards Windows is done with all pieces.
            unsafe { waveOutReset(self.out) };
            while !self.pieces.is_empty() {
                self.drop_first();
            }
            // SAFETY: nothing is being played any more, and nobody uses `out` afterwards.
            unsafe { waveOutClose(self.out) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 25 ms of sound.
    const PIECE: usize = 4800;

    /// Begins late, and then plays for as long as the sound lasts.
    struct Late(Instant, usize, usize);

    static LATE_PLAYED: AtomicUsize = AtomicUsize::new(0);

    fn late(_: u32, _: u8) -> Option<Box<dyn Output>> {
        std::thread::sleep(Duration::from_millis(80));
        Some(Box::new(Late(Instant::now(), 0, 0)))
    }

    impl Output for Late {
        fn play(&mut self, _: Vec<u8>) {
            self.1 += 1;
        }

        fn played(&mut self) -> usize {
            let new = ((self.0.elapsed().as_millis() / 25) as usize).min(self.1) - self.2;
            self.2 += new;
            LATE_PLAYED.fetch_add(new, Ordering::AcqRel);
            new
        }
    }

    /// Sends `count` pieces, four at a time as Linux does, and returns when each was over.
    fn listen(orders: &Sender<Order>, woken: &Receiver<()>, count: u64, clock: &Arc<Clock>) -> Vec<u128> {
        let play = || orders.send(Order::Play { sound: vec![0; PIECE], clock: clock.clone() }).unwrap();
        orders.send(Order::Open { rate: 48_000, channels: 2 }).unwrap();
        (0..4).for_each(|_| play());
        assert!(woken.recv_timeout(Duration::from_millis(60)).is_err(), "it did not wait for its start");
        let begin = Instant::now();
        orders.send(Order::Start).unwrap();
        let (mut times, mut sent) = (Vec::new(), 4);
        while (times.len() as u64) < count {
            woken.recv_timeout(Duration::from_secs(2)).expect("the clock stands still");
            while (times.len() as u64) < clock.heard.load(Ordering::Acquire) {
                times.push(begin.elapsed().as_millis());
                if sent < count {
                    play();
                    sent += 1;
                }
            }
        }
        times
    }

    #[test]
    fn the_clock_does_not_wait_for_a_late_speaker_and_the_end_is_heard() {
        for open in [late as Open, |_, _| None] {
            let ((orders, inbox), (wakes, woken)) = (mpsc::channel(), mpsc::channel());
            let thread = std::thread::spawn(move || run(&inbox, open, &|| wakes.send(()).unwrap_or(())));
            let clock = Arc::new(Clock::default());
            let times = listen(&orders, &woken, 20, &clock);
            assert!((20..80).contains(&times[0]) && (495..650).contains(&times[19]), "{times:?}");
            let behind = clock.behind.load(Ordering::Acquire);
            if open(48_000, 2).is_some() {
                assert!((PIECE..PIECE * 9).contains(&(behind as usize)), "{behind}");
                orders.send(Order::Stop).unwrap();
                orders.send(Order::Close).unwrap();
                std::thread::sleep(Duration::from_millis(400));
                assert_eq!(LATE_PLAYED.load(Ordering::Acquire), 20);
            } else {
                assert_eq!(behind, 0);
            }
            // A pause holds back what is not over, and nothing is lost.
            let clock = Arc::new(Clock::default());
            orders.send(Order::Open { rate: 48_000, channels: 2 }).unwrap();
            for _ in 0..4 {
                orders.send(Order::Play { sound: vec![0; PIECE], clock: clock.clone() }).unwrap();
            }
            orders.send(Order::Start).unwrap();
            woken.recv_timeout(Duration::from_secs(2)).unwrap();
            orders.send(Order::Stop).unwrap();
            std::thread::sleep(Duration::from_millis(150));
            let heard = clock.heard.load(Ordering::Acquire);
            assert!((1..4).contains(&heard), "{heard}");
            orders.send(Order::Start).unwrap();
            std::thread::sleep(Duration::from_millis(250));
            assert_eq!(clock.heard.load(Ordering::Acquire), 4);
            drop(orders);
            thread.join().unwrap();
        }
    }

    /// Plays a quiet tone of one second on this computer.
    #[test]
    #[cfg(windows)]
    #[ignore = "makes a sound"]
    fn this_computer_plays_a_tone_in_its_time() {
        let mut speaker = windows::Speaker::open(48_000, 2).expect("this computer has a speaker");
        let sample = |i: usize| ((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 500.0) as i16;
        let tone: Vec<u8> = (0..48_000).flat_map(|i| [sample(i); 2]).flat_map(i16::to_le_bytes).collect();
        let begin = Instant::now();
        for piece in tone.chunks(tone.len() / 10) {
            speaker.play(piece.to_vec());
        }
        let mut played = 0;
        while played < 10 && begin.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(TICK);
            played += speaker.played();
        }
        println!("one second took {:?}", begin.elapsed());
        assert!(played == 10 && (900..1500).contains(&begin.elapsed().as_millis()));
        speaker.play(vec![0; 192_000]);
        assert_eq!(speaker.played(), 0);
    }

    #[test]
    #[cfg(windows)]
    #[ignore = "needs a speaker"]
    fn this_computer_keeps_up_with_the_clock() {
        let (wakes, woken) = mpsc::channel();
        let orders = start(move || wakes.send(()).unwrap_or(()));
        for round in 0..6 {
            let clock = Arc::new(Clock::default());
            let times = listen(&orders, &woken, 40, &clock);
            let behind = clock.behind.load(Ordering::Acquire) / 192;
            println!("round {round}: first after {} ms, last after {} ms, {behind} ms behind", times[0], times[39]);
            assert!(times[0] < 80 && (990..1200).contains(&times[39]), "{times:?}");
            // The very first one takes longer to open.
            assert!(round == 0 || (1..400).contains(&behind));
            orders.send(Order::Stop).unwrap();
            orders.send(Order::Close).unwrap();
        }
    }
}
