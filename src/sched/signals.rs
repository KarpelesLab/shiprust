//! Ctrl-C and its relatives, delivered to the schedulers that are running.
//!
//! Signal dispositions belong to the whole process, and a scheduler must
//! learn of a signal without looking for it. So there is one listener for
//! the process: a thread that sleeps in [`Signals::wait`] and tells every
//! scheduler that subscribed. It is started with the first subscription and
//! then stays, for when no scheduler runs a signal must still do what it
//! does to a program that never listened: the thread then stops listening
//! and sends the signal to the process again.
//!
//! Linux and macOS: `SIGINT`, `SIGTERM`, `SIGHUP`. Windows: Ctrl-C, and the
//! console being closed or the system shutting down (which leave the
//! process a few seconds before it is terminated).

use oscall::process::{Signal, Signals};
use std::sync::Mutex;

/// Why a build was asked to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// Ctrl-C: `SIGINT`.
    Interrupt,
    /// `SIGTERM`, or the system shutting down.
    Terminate,
    /// The terminal is gone: `SIGHUP`.
    Hangup,
    /// The program itself asked: [`Canceller::cancel`](super::Canceller::cancel).
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    Cancelled,
}

type Listener = Box<dyn Fn(Cause) + Send>;

struct Hub {
    /// Whether the listening thread is there.
    listening: bool,
    next_id: u64,
    listeners: Vec<(u64, Listener)>,
}

static HUB: Mutex<Hub> = Mutex::new(Hub {
    listening: false,
    next_id: 0,
    listeners: Vec::new(),
});

fn hub() -> std::sync::MutexGuard<'static, Hub> {
    // A listener that panicked has not left the list in a bad state.
    HUB.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A scheduler's place among those told of signals; dropping it gives the
/// place up.
pub struct Subscription(u64);

impl Drop for Subscription {
    fn drop(&mut self) {
        hub().listeners.retain(|(id, _)| *id != self.0);
    }
}

/// Has `listener` called, on a thread of its own, for each signal that asks
/// the program to stop, until the subscription is dropped. `None` when
/// signals cannot be listened to; they then do what they do by default.
pub fn subscribe(listener: Listener) -> Option<Subscription> {
    let mut hub = hub();
    if !hub.listening {
        let signals = Signals::new(&[Signal::INTERRUPT, Signal::TERMINATE, Signal::HANGUP]).ok()?;
        std::thread::Builder::new()
            .name("ship-signals".into())
            .spawn(move || listen(signals))
            .ok()?;
        hub.listening = true;
    }
    let id = hub.next_id;
    hub.next_id += 1;
    hub.listeners.push((id, listener));
    Some(Subscription(id))
}

fn cause(signal: Signal) -> Cause {
    if signal == Signal::INTERRUPT {
        Cause::Interrupt
    } else if signal == Signal::HANGUP {
        Cause::Hangup
    } else {
        Cause::Terminate
    }
}

fn listen(signals: Signals) {
    loop {
        let signal = match signals.wait(None) {
            Ok(Some(signal)) => signal,
            Ok(None) => continue,
            Err(e) if e.kind() == oscall::ErrorKind::Interrupted => continue,
            Err(_) => {
                hub().listening = false;
                return;
            }
        };
        let mut hub = hub();
        if hub.listeners.is_empty() {
            // Nobody to tell: the signal is to do what it would have done
            // had nobody listened. Stop listening, which puts back what was
            // there before, and send it again. All under the lock, so that a
            // scheduler starting now waits and then listens anew.
            hub.listening = false;
            drop(signals);
            deliver(signal);
            return;
        }
        for (_, listener) in &hub.listeners {
            listener(cause(signal));
        }
    }
}

/// Sends `signal` to this process again, now that nothing listens to it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn deliver(signal: Signal) {
    use oscall::process::unix::SignalExt;
    let _ = oscall::process::unix::send_signal(std::process::id(), signal.as_raw());
}

/// What Windows does to a console program that does not handle the event:
/// it ends it, with this status.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn deliver(_signal: Signal) {
    const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
    std::process::exit(STATUS_CONTROL_C_EXIT as i32);
}
