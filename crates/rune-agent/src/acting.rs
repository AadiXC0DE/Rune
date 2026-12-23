//! Which child a thread acts for.
//!
//! A child decides its calls on the thread that runs it, through its parent's
//! own policy. Its parent can then name the child in a question it asks, and
//! judge the call where it runs, without every step on the way knowing that
//! children exist.

use std::cell::RefCell;

use camino::{Utf8Path, Utf8PathBuf};
use rune_tools::contract::ExecutionContext;

use crate::steering::Cancellation;

/// The child a thread acts for.
#[derive(Clone, Debug)]
pub struct Actor {
    /// What it is called.
    pub name: String,
    /// Its ordinal among the children of its session.
    pub seq: Option<u64>,
    /// Where its calls run, for a child with a working copy.
    pub context: Option<ExecutionContext>,
    /// What stops it.
    pub cancellation: Cancellation,
}

thread_local! {
    static ACTING: RefCell<Option<Actor>> = const { RefCell::new(None) };
}

fn read<R>(read: impl FnOnce(&Actor) -> Option<R>) -> Option<R> {
    ACTING.with(|slot| slot.borrow().as_ref().and_then(read))
}

/// The ordinal of the child this thread acts for.
#[must_use]
pub fn seq() -> Option<u64> {
    read(|actor| actor.seq)
}

/// The name of the child this thread acts for.
#[must_use]
pub fn name() -> Option<String> {
    read(|actor| Some(actor.name.clone()))
}

/// Where the call at hand runs, when that is a child's working copy and not the
/// project.
#[must_use]
pub fn context() -> Option<ExecutionContext> {
    read(|actor| actor.context.as_ref().map(ExecutionContext::fork))
}

/// The folder the call at hand works in: a child's working copy, or `workspace`.
#[must_use]
pub fn workspace(workspace: &Utf8Path) -> Utf8PathBuf {
    read(|actor| Some(actor.context.as_ref()?.workspace.clone()))
        .unwrap_or_else(|| workspace.to_owned())
}

/// Whether the child this thread acts for was stopped meanwhile.
#[must_use]
pub fn stopped() -> bool {
    read(|actor| Some(actor.cancellation.is_cancelled())).unwrap_or(false)
}

/// Runs `work` as though a child with this ordinal did it.
pub fn as_child<R>(seq: u64, work: impl FnOnce() -> R) -> R {
    let _acting = Acting::enter(Actor {
        name: format!("child-{seq}"),
        seq: Some(seq),
        context: None,
        cancellation: Cancellation::new(),
    });
    work()
}

/// Marks this thread as acting for a child until dropped.
#[derive(Debug)]
pub struct Acting(Option<Actor>);

impl Acting {
    /// Acts for `actor` from now on.
    #[must_use]
    pub fn enter(actor: Actor) -> Self {
        Self(ACTING.with(|slot| slot.replace(Some(actor))))
    }
}

impl Drop for Acting {
    fn drop(&mut self) {
        ACTING.with(|slot| slot.replace(self.0.take()));
    }
}
