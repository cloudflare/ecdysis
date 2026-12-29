use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use futures::{Stream, StreamExt};
use tokio::sync::watch::{channel, Receiver, Sender};
use tokio_stream::wrappers::WatchStream;

use super::ExitCondition;

/// None means run
type RunState = Option<ExitCondition>;

#[allow(dead_code)]
pub(crate) struct Supervisor {
    tx: Sender<RunState>,
    rx: Receiver<RunState>,
    state: RunState,
}

impl Supervisor {
    pub(crate) fn new() -> Self {
        let state = None;
        let (tx, rx) = channel(state);

        Self { tx, rx, state }
    }
}

impl Default for Supervisor {
    fn default() -> Self {
        Self::new()
    }
}

pub enum StopOnShutdown {
    Yes,
    No,
}

impl StopOnShutdown {
    fn should_continue(&self, state: &RunState) -> bool {
        match state {
            None => true,
            Some(ExitCondition::Upgrade) => false,
            // The following arm makes Self::No return true, and Self::yes return false.
            Some(ExitCondition::Stop) | Some(ExitCondition::PartialStop) => {
                matches!(self, StopOnShutdown::No)
            }
        }
    }
}

impl Supervisor {
    pub(crate) fn stop_all(&mut self, ec: ExitCondition) -> Result<(), String> {
        log::warn!("Parent stopping listening streams for {ec:?}");
        self.tx
            .send(Some(ec))
            .map_err(|e| format!("Error stopping supervisor: {e:?}"))
    }

    pub(crate) fn supervise_stream<S>(
        &self,
        stream: S,
        stop_on_shutdown: StopOnShutdown,
    ) -> StoppableStream<S>
    where
        S: Stream + Unpin,
    {
        StoppableStream::new(stream, stop_on_shutdown, self.rx.clone())
    }

    pub(crate) fn supervise<S>(&self, socket: S, stop_on_shutdown: StopOnShutdown) -> Stoppable<S> {
        Stoppable::new(socket, stop_on_shutdown, self.rx.clone())
    }
}

pub struct StoppableStream<S> {
    stream: S,
    stop_on_shutdown: StopOnShutdown,
    rx: WatchStream<RunState>,
    state: RunState,
}

impl<S> StoppableStream<S> {
    fn new(stream: S, stop_on_shutdown: StopOnShutdown, rx: Receiver<RunState>) -> Self {
        Self {
            stream,
            stop_on_shutdown,
            rx: WatchStream::new(rx),
            state: None,
        }
    }
}

impl<S> Stream for StoppableStream<S>
where
    S: Stream + Unpin,
{
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        while let Poll::Ready(Some(state)) = self.rx.poll_next_unpin(cx) {
            self.state = state;
        }
        if self.stop_on_shutdown.should_continue(&self.state) {
            self.stream.poll_next_unpin(cx)
        } else {
            Poll::Ready(None)
        }
    }
}

/// A wrapper around something that has long-running async functions which should be interrupted
/// during a shutdown.
pub struct Stoppable<S> {
    s: S,
    rx: Receiver<RunState>,
    stop_on_shutdown: StopOnShutdown,
}

impl<S> Stoppable<S> {
    fn new(s: S, stop_on_shutdown: StopOnShutdown, rx: Receiver<RunState>) -> Self {
        Self {
            s,
            rx,
            stop_on_shutdown,
        }
    }

    /// Returns a direct reference to inner object, allowing direct _uninterrupted_ operations.
    pub fn as_unstoppable_ref(&self) -> &S {
        &self.s
    }

    /// Like [`Stoppable::as_unstoppable_ref`], but with mutable access.
    pub fn as_unstoppable_mut(&mut self) -> &mut S {
        &mut self.s
    }

    async fn block_until_should_shutdown(
        stop_on_shutdown: &StopOnShutdown,
        mut rx: Receiver<Option<ExitCondition>>,
    ) {
        loop {
            if !stop_on_shutdown.should_continue(&rx.borrow()) {
                return;
            }

            if let Err(_e) = rx.changed().await {
                if rx.borrow().is_none() {
                    // This should ideally never happen in normal operation, but is documented as a
                    // risk in method documentation for Stoppable and TokioEcdysis.
                    log::error!("Supervisor for Stoppable<S> was dropped before proper shutdown signal was received, unconditionally stopping");
                    return;
                }

                // A stop was already delivered and this Stoppable opted out of shutdown.
                std::future::pending::<()>().await;
            }
        }
    }

    /// Takes a closure given a reference to the inner object. The closure should return a future
    /// that does the desired operation on the inner object. The future will be run, but
    /// interrupted as soon as stopped by the associated supervisor (e.g. [`super::TokioEcdysis`]
    /// for stoppable sockets and streams). None is returned if the future was interrupted.
    /// Note that the future will also be forcefully interrupted if the associated supervisor is
    /// dropped before a proper shutdown notification is received. For a
    /// [`super::TokioEcdysis`] returned by [`super::TokioEcdysisBuilder::ready()`], this occurs
    /// when the upgrade future and all `Arc` handles to that instance have been dropped without a
    /// shutdown being signalled.
    pub async fn until_stopped<'a, O, F>(&'a self, f: impl FnOnce(&'a S) -> F) -> Option<O>
    where
        F: Future<Output = O>,
    {
        let rx = self.rx.clone();
        tokio::select! {
            // Bias towards stopping so that operations cannot start if a stop
            // has already been signalled.
            biased;

            _ = Self::block_until_should_shutdown(&self.stop_on_shutdown, rx) => None,
            output = f(&self.s) => Some(output),
        }
    }

    /// Like [`Stoppable::until_stopped()`], but with mutable access.
    pub async fn until_stopped_mut<'a, O, F>(
        &'a mut self,
        f: impl FnOnce(&'a mut S) -> F,
    ) -> Option<O>
    where
        F: Future<Output = O>,
    {
        let rx = self.rx.clone();
        let stop_on_shutdown = &self.stop_on_shutdown;
        tokio::select! {
            // Bias towards stopping so that operations cannot start if a stop
            // has already been signalled.
            biased;

            _ = Self::block_until_should_shutdown(stop_on_shutdown, rx) => None,
            output = f(&mut self.s) => Some(output),
        }
    }
}
