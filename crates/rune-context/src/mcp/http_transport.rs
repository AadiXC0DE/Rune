//! Resume interrupted socket reads without replaying an HTTP request.

use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ureq::Error;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector as UreqConnector, DefaultConnector, NextTimeout,
    Transport as UreqTransport,
};

/// Time between checks whether a read is still wanted.
const LOOK: Duration = Duration::from_millis(100);

/// Ends the reads of a session from another thread, and their connections with
/// them. Where no handshake was made, that is how a server is told that nobody
/// waits for its answer.
#[derive(Debug, Default)]
pub(super) struct HangUp {
    /// Whether reads look for it at all.
    pub(super) watched: AtomicBool,
    /// Set once nothing is waited for any more.
    pub(super) now: AtomicBool,
}

#[derive(Debug, Default)]
pub(super) struct Connector {
    pub(super) inner: DefaultConnector,
    /// Longest a connection may stay silent, when that is bounded.
    pub(super) silence: Option<Duration>,
    /// Ends the reads of its connections.
    pub(super) hang_up: Arc<HangUp>,
}

impl UreqConnector for Connector {
    type Out = Transport;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, Error> {
        let transport = self.inner.connect(details, chained)?;
        Ok(
            transport
                .map(|transport| Transport(transport, self.silence, Arc::clone(&self.hang_up))),
        )
    }
}

#[derive(Debug)]
pub(super) struct Transport(Box<dyn UreqTransport>, Option<Duration>, Arc<HangUp>);

impl UreqTransport for Transport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, mut timeout: NextTimeout) -> Result<bool, Error> {
        // A call may go on for as long as its server reports progress, and a
        // read nobody waits for any more must not last as long as that.
        if let Some(silence) = self.1
            && *timeout.after > silence
        {
            timeout.after = silence.into();
        }
        // ureq's TCP transport forwards EINTR from read, unlike Read::read_exact.
        // The read made no progress, so resume it on the same connection and
        // buffers. Reissuing the request could execute a tool twice.
        resume_read(timeout, |next| {
            if self.2.watched.load(Ordering::SeqCst) {
                watch_read(next, &self.2, |slice| self.0.await_input(slice))
            } else {
                self.0.await_input(next)
            }
        })
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

/// Reads in slices, between which it is seen whether the answer is still wanted.
/// A slice that ends without a byte has taken nothing, so the next goes on.
fn watch_read<T>(
    timeout: NextTimeout,
    hang_up: &HangUp,
    mut read: impl FnMut(NextTimeout) -> Result<T, Error>,
) -> Result<T, Error> {
    let started = Instant::now();
    loop {
        if hang_up.now.load(Ordering::SeqCst) {
            return Err(Error::Io(ErrorKind::ConnectionAborted.into()));
        }
        let left = timeout.after.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        let slice = NextTimeout {
            after: left.min(LOOK).into(),
            reason: timeout.reason,
        };
        match read(slice) {
            Err(Error::Timeout(_)) => {}
            result => return result,
        }
    }
}

fn resume_read<T>(
    timeout: NextTimeout,
    mut read: impl FnMut(NextTimeout) -> Result<T, Error>,
) -> Result<T, Error> {
    let started = Instant::now();
    let mut next = timeout;
    loop {
        match read(next) {
            Err(Error::Io(error)) if error.kind() == ErrorKind::Interrupted => {
                if !timeout.after.is_not_happening() {
                    let remaining = timeout.after.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(Error::Timeout(timeout.reason));
                    }
                    next.after = remaining.into();
                }
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timeout(after: Duration) -> NextTimeout {
        NextTimeout {
            after: after.into(),
            reason: ureq::Timeout::Global,
        }
    }

    #[test]
    fn interrupted_reads_resume_with_the_remaining_budget() {
        let original = timeout(Duration::from_secs(5));
        let mut calls = 0;
        let result = resume_read(original, |next| {
            assert_eq!(next.reason, original.reason);
            assert!(next.after <= original.after);
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from(ErrorKind::Interrupted).into())
            } else {
                Ok("the same response")
            }
        });
        assert_eq!(result.expect("read resumed"), "the same response");
        assert_eq!(calls, 3);
    }

    #[test]
    fn interruption_does_not_restart_an_expired_budget() {
        let mut calls = 0;
        let result: Result<(), Error> = resume_read(timeout(Duration::ZERO), |_| {
            calls += 1;
            Err(std::io::Error::from(ErrorKind::Interrupted).into())
        });
        assert!(matches!(result, Err(Error::Timeout(ureq::Timeout::Global))));
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_watched_read_goes_on_until_its_time_is_over_or_it_is_ended() {
        let hang_up = HangUp::default();
        let silent = |slice: NextTimeout| -> Result<(), Error> {
            assert!(!slice.after.is_zero() && *slice.after <= LOOK);
            std::thread::sleep(*slice.after);
            Err(Error::Timeout(slice.reason))
        };
        let result = watch_read(timeout(LOOK * 3), &hang_up, silent);
        assert!(matches!(result, Err(Error::Timeout(ureq::Timeout::Global))));

        let mut calls = 0;
        let result = watch_read(timeout(Duration::from_secs(600)), &hang_up, |slice| {
            calls += 1;
            if calls == 3 {
                hang_up.now.store(true, Ordering::SeqCst);
            }
            Err::<(), _>(Error::Timeout(slice.reason))
        });
        assert!(
            matches!(result, Err(Error::Io(error)) if error.kind() == ErrorKind::ConnectionAborted)
        );
        assert_eq!(calls, 3);
    }

    #[test]
    fn other_read_errors_are_returned_immediately() {
        let mut calls = 0;
        let result: Result<(), Error> = resume_read(timeout(Duration::from_secs(5)), |_| {
            calls += 1;
            Err(std::io::Error::from(ErrorKind::ConnectionReset).into())
        });
        assert!(
            matches!(result, Err(Error::Io(error)) if error.kind() == ErrorKind::ConnectionReset)
        );
        assert_eq!(calls, 1);
    }
}
