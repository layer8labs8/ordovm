//! Looks at the machines when there is something to see. Looking all the time, as often as the
//! screen is redrawn, would keep this computer busy while nothing happens.

use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use iced::Subscription;
use iced::futures::Stream;
use iced::futures::stream::unfold;
use iced::futures::task::AtomicWaker;

use crate::Message;

static CHANGED: AtomicBool = AtomicBool::new(false);
static WAKER: AtomicWaker = AtomicWaker::new();

/// Not more often than a usual screen shows a new picture.
const BETWEEN: Duration = Duration::from_millis(15);

/// A machine has a new picture, text or message.
pub fn changed() {
    CHANGED.store(true, Ordering::Release);
    WAKER.wake();
}

/// One [`Message::Tick`] soon after [`changed`], however often that was called.
pub fn when_changed() -> Subscription<Message> {
    Subscription::run(ticks)
}

fn ticks() -> impl Stream<Item = Message> {
    unfold(None, |last: Option<Instant>| async move {
        poll_fn(|cx| {
            WAKER.register(cx.waker());
            if CHANGED.load(Ordering::Acquire) { Poll::Ready(()) } else { Poll::Pending }
        })
        .await;
        if let Some(early) = last.and_then(|last| BETWEEN.checked_sub(last.elapsed())) {
            tokio::time::sleep(early).await;
        }
        CHANGED.store(false, Ordering::Release);
        Some((Message::Tick, Some(Instant::now())))
    })
}
