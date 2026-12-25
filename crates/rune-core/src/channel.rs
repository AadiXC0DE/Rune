//! Hands values from one thread to another, compiled small.
//!
//! Used as `std::sync::mpsc` is, with its errors. That one brings three kinds of
//! queue for every type sent, each written to be fast without a lock, 3 to 5 KB
//! together. This is one queue behind a lock, which a few messages never notice.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub use std::sync::mpsc::{RecvError, RecvTimeoutError, SendError, TryRecvError};

/// A channel that takes any number of values.
pub fn unbounded<T>() -> (Sender<T>, Receiver<T>) {
    bounded(usize::MAX)
}

/// A channel that holds up to `room` values, one at least. A sender waits while
/// it is full.
pub fn bounded<T>(room: usize) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        queue: Mutex::new(Queue {
            values: VecDeque::new(),
            room: room.max(1),
            senders: 1,
            received: true,
        }),
        filled: Condvar::new(),
        emptied: Condvar::new(),
    });
    (Sender(Arc::clone(&shared)), Receiver(shared))
}

struct Shared<T> {
    queue: Mutex<Queue<T>>,
    /// A value came, or the last sender went.
    filled: Condvar,
    /// A value was taken, or the receiver went.
    emptied: Condvar,
}

struct Queue<T> {
    values: VecDeque<T>,
    room: usize,
    senders: usize,
    /// Whether anybody is there to take a value.
    received: bool,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, Queue<T>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the next value, waiting for one until `deadline` if there is one.
    fn take(&self, deadline: Option<Instant>) -> Result<T, RecvTimeoutError> {
        let mut queue = self.lock();
        loop {
            if let Some(value) = queue.values.pop_front() {
                drop(queue);
                self.emptied.notify_one();
                return Ok(value);
            }
            if queue.senders == 0 {
                return Err(RecvTimeoutError::Disconnected);
            }
            queue = if let Some(deadline) = deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(RecvTimeoutError::Timeout);
                }
                let woken = self.filled.wait_timeout(queue, left);
                woken.unwrap_or_else(PoisonError::into_inner).0
            } else {
                let woken = self.filled.wait(queue);
                woken.unwrap_or_else(PoisonError::into_inner)
            };
        }
    }
}

/// The end that gives values. It can be cloned; the channel closes with the last.
pub struct Sender<T>(Arc<Shared<T>>);

impl<T> Sender<T> {
    /// Gives a value, waiting for room if the channel is full.
    ///
    /// Gets the value back when nobody is left to take it.
    pub fn send(&self, value: T) -> Result<(), SendError<T>> {
        let mut queue = self.0.lock();
        while queue.received && queue.values.len() >= queue.room {
            let woken = self.0.emptied.wait(queue);
            queue = woken.unwrap_or_else(PoisonError::into_inner);
        }
        if !queue.received {
            return Err(SendError(value));
        }
        queue.values.push_back(value);
        drop(queue);
        self.0.filled.notify_one();
        Ok(())
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        let mut queue = self.0.lock();
        queue.senders = queue.senders.saturating_add(1);
        drop(queue);
        Self(Arc::clone(&self.0))
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let mut queue = self.0.lock();
        queue.senders = queue.senders.saturating_sub(1);
        let last = queue.senders == 0;
        drop(queue);
        if last {
            self.0.filled.notify_one();
        }
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sender { .. }")
    }
}

/// The end that takes values, in the order they were given.
pub struct Receiver<T>(Arc<Shared<T>>);

impl<T> Receiver<T> {
    /// Waits for a value. Fails when none is left and every sender is gone.
    pub fn recv(&self) -> Result<T, RecvError> {
        self.0.take(None).map_err(|_| RecvError)
    }

    /// Waits for a value for as long as `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvTimeoutError> {
        self.0.take(Instant::now().checked_add(timeout))
    }

    /// Takes a value that is there already.
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.0
            .take(Some(Instant::now()))
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => TryRecvError::Empty,
                RecvTimeoutError::Disconnected => TryRecvError::Disconnected,
            })
    }

    /// The values that are there already.
    pub fn try_iter(&self) -> impl Iterator<Item = T> {
        std::iter::from_fn(|| self.try_recv().ok())
    }
}

/// Every value until the channel closes.
impl<T> IntoIterator for Receiver<T> {
    type Item = T;
    type IntoIter = Values<T>;

    fn into_iter(self) -> Values<T> {
        Values(self)
    }
}

/// Goes through what a [`Receiver`] gets, and keeps it until it is dropped.
#[derive(Debug)]
pub struct Values<T>(Receiver<T>);

impl<T> Iterator for Values<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.0.recv().ok()
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let mut queue = self.0.lock();
        queue.received = false;
        // Dropped after the lock is let go: a value may hold an end of a channel.
        let left = std::mem::take(&mut queue.values);
        drop(queue);
        drop(left);
        self.0.emptied.notify_all();
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Receiver { .. }")
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    #[test]
    fn values_of_many_senders_all_arrive_and_each_ones_in_order() {
        for room in [1, 3, usize::MAX] {
            let (sender, receiver) = bounded(room);
            let senders: Vec<_> = (0..4)
                .map(|from| {
                    let sender = sender.clone();
                    thread::spawn(move || {
                        for value in 0..500 {
                            sender.send((from, value)).expect("taken");
                        }
                    })
                })
                .collect();
            drop(sender);
            let mut next = [0; 4];
            for (from, value) in receiver {
                assert_eq!(value, next[from], "sender {from}");
                next[from] += 1;
            }
            assert_eq!(next, [500; 4]);
            for sender in senders {
                sender.join().expect("sender");
            }
        }
    }

    #[test]
    fn a_wait_ends_with_a_value_the_time_or_the_last_sender() {
        let (sender, receiver) = unbounded();
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
        let soon = Duration::from_millis(20);
        let begun = Instant::now();
        assert_eq!(receiver.recv_timeout(soon), Err(RecvTimeoutError::Timeout));
        assert!(begun.elapsed() >= soon);

        let second = sender.clone();
        let sending = thread::spawn(move || {
            thread::sleep(soon);
            second.send(7).expect("taken");
        });
        assert_eq!(receiver.recv_timeout(LONG), Ok(7));
        sending.join().expect("sender");

        // What was given before the sender went is still there.
        sender.send(8).expect("taken");
        sender.send(9).expect("taken");
        let going = thread::spawn(move || {
            thread::sleep(soon);
            drop(sender);
        });
        assert_eq!(receiver.try_iter().collect::<Vec<_>>(), [8, 9]);
        assert_eq!(
            receiver.recv_timeout(LONG),
            Err(RecvTimeoutError::Disconnected)
        );
        assert_eq!(receiver.recv(), Err(RecvError));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Disconnected));
        going.join().expect("sender");
    }

    #[test]
    fn a_full_channel_holds_its_sender_until_there_is_room_or_nobody_left() {
        let (sender, receiver) = bounded(1);
        sender.send(1).expect("room");
        let waiting = thread::spawn(move || {
            let second = sender.send(2);
            (second, sender.send(3))
        });
        thread::sleep(Duration::from_millis(20));
        assert!(!waiting.is_finished());
        assert_eq!(receiver.recv(), Ok(1));
        while receiver.0.lock().values.is_empty() {
            thread::yield_now();
        }
        drop(receiver);
        let sent = waiting.join().expect("sender");
        assert_eq!(sent, (Ok(()), Err(SendError(3))));
    }

    #[test]
    fn what_nobody_took_is_dropped_with_the_receiver() {
        let (sender, receiver) = unbounded();
        let (reply, answer) = unbounded::<()>();
        sender.send(reply).expect("taken");
        drop(receiver);
        assert_eq!(answer.recv(), Err(RecvError));
    }
}
