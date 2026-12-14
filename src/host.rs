use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Shared by the signal handler, both listeners and their workers.
#[derive(Clone, Default)]
pub struct StopHandle {
    requested: Arc<AtomicBool>,
    deadline: Option<Instant>,
}

impl StopHandle {
    pub fn after(duration: Duration) -> io::Result<Self> {
        let deadline = Instant::now().checked_add(duration).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "host stop interval is too long",
            )
        })?;
        Ok(Self {
            deadline: Some(deadline),
            ..Self::default()
        })
    }

    pub fn request_stop(&self) {
        self.requested.store(true, Ordering::Relaxed);
    }

    pub fn is_requested(&self) -> bool {
        self.requested.load(Ordering::Relaxed)
            || self.deadline.is_some_and(|at| Instant::now() >= at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_observe_stop_requests_and_deadlines() {
        let stop = StopHandle::default();
        let worker = stop.clone();
        assert!(!worker.is_requested());
        stop.request_stop();
        assert!(worker.is_requested());

        let expired = StopHandle::after(Duration::ZERO).unwrap();
        assert!(expired.clone().is_requested());
        assert!(StopHandle::after(Duration::MAX).is_err());
    }
}
