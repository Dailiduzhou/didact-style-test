use std::pin::Pin;
use std::future::Future;
use std::task::{Context, Poll, Waker, RawWaker, RawWakerVTable};

static VTABLE: RawWakerVTable = RawWakerVTable::new(
    |_| RawWaker::new(std::ptr::null(), &VTABLE),
    |_| {},
    |_| {},
    |_| {},
);

fn dummy_waker() -> Waker {
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

// A Future that returns Pending on the first poll, Ready afterwards.
#[derive(Debug)]
#[allow(dead_code)]
struct SecondTime { ready: bool }
impl Future for SecondTime {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context) -> Poll<()> {
        if self.ready { Poll::Ready(()) } else {
            self.ready = true;
            Poll::Pending
        }
    }
}

#[derive(Debug)]
#[allow(dead_code)]
enum ChannelState {
    Idle { data: usize },
    Sent { data: usize },
    Received { data: usize },
}

fn main() {
    println!("=== enum state machine demo ===");
    let mut state = ChannelState::Idle { data: 0 };
    poll_channel(&mut state);
    println!("state now: {:?}", state);
    poll_channel(&mut state);
    println!("state now: {:?}", state);

    println!("=== hand-driven async fn demo ===");
    let mut fut = RunFuture { second: SecondTime { ready: false }, phase: 1 };
    let waker = dummy_waker();
    let mut cx = Context::from_waker(&waker);
    let r1 = unsafe { Pin::new_unchecked(&mut fut) }.poll(&mut cx);
    println!("poll 1 -> {:?}, phase after = {:?}", r1, fut.phase);
    let r2 = unsafe { Pin::new_unchecked(&mut fut) }.poll(&mut cx);
    println!("poll 2 -> {:?}, phase after = {:?}", r2, fut.phase);
    let r3 = unsafe { Pin::new_unchecked(&mut fut) }.poll(&mut cx);
    println!("poll 3 -> {:?}", r3);
}

// Hand-written equivalent of:
//   async fn run() {
//       a().await;
//       b().await;
//   }
#[derive(Debug)]
#[allow(dead_code)]
struct RunFuture { second: SecondTime, phase: i32 }

impl Future for RunFuture {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<()> {
        let this = self.get_mut();
        loop {
            match this.phase {
                1 => {
                    this.phase = 2;
                    // == a().await: a future that is ready immediately
                }
                2 => {
                    match Pin::new(&mut this.second).poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(()) => { this.phase = 3; }
                    }
                }
                _ => return Poll::Ready(()),
            }
        }
    }
}

fn poll_channel(state: &mut ChannelState) {
    match state {
        ChannelState::Idle { .. } => { *state = ChannelState::Sent { data: 1 }; }
        ChannelState::Sent { .. } => { *state = ChannelState::Received { data: 2 }; }
        _ => {}
    }
}
