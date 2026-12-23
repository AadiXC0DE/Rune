//! The hosts one call's commands may reach, and asking the user about more.

use std::sync::{Arc, Mutex, PoisonError};

use rune_core::error::Result;
use rune_core::hosts::{Host, HostList};
use rune_exec::Process;
pub use rune_exec::network::Hosts;
use rune_exec::network::{Gate, Refusal};

use crate::contract::{ExecutionContext, ToolOutput};
use crate::shell::{looks_disconnected, push_line};

/// Most hosts a call asks about at once, and most times it runs again.
const MOST_QUESTIONS: usize = 5;

/// Added to a failed command's output when it seems to have connected without
/// the proxy it was given.
pub const GATE_NOTICE: &str = "[this command reaches only the hosts in network_hosts, and only \
     through the proxy in HTTP_PROXY and HTTPS_PROXY; a direct connection and a name lookup fail. \
     The user can allow every host with --network]";

/// What the commands of one call may reach: what their session may, and what
/// the user allowed for this call.
#[derive(Debug)]
pub struct CallHosts {
    session: Arc<Hosts>,
    once: HostList,
    /// Hosts its commands were refused that no list names.
    unlisted: Mutex<Vec<(Host, u16)>>,
}

impl CallHosts {
    /// Starts from what a session's commands may reach.
    #[must_use]
    pub fn new(session: Arc<Hosts>, once: HostList) -> Self {
        Self {
            session,
            once,
            unlisted: Mutex::default(),
        }
    }

    /// What the session's commands may reach, without what one call was given.
    #[must_use]
    pub fn of_the_session(&self) -> Arc<Hosts> {
        Arc::clone(&self.session)
    }

    /// Opens the way for one command.
    pub(crate) fn gate(&self) -> Result<Gate> {
        Ok(Gate::open(&self.session, self.once.clone())?)
    }

    /// The unlisted hosts the user has not decided about.
    fn undecided(&self) -> Vec<(Host, u16)> {
        let mut hosts = self
            .unlisted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        hosts.retain(|(host, port)| !self.session.declined(host, *port));
        hosts.truncate(MOST_QUESTIONS);
        hosts
    }
}

/// Says in a command's result which hosts it was refused.
///
/// One that ended well may not have needed them, but the model should not take
/// what it printed for the whole.
pub(crate) fn tell_refused(
    text: &mut String,
    ended_well: bool,
    process: &Process,
    context: &ExecutionContext,
) {
    let (Some(gate), Some(hosts)) = (process.gate(), &context.hosts) else {
        return;
    };
    let mut refused = gate.refused();
    let mut known = hosts
        .unlisted
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for one in &refused {
        let host = (one.host.clone(), one.port);
        if one.why == Refusal::Unlisted && !known.contains(&host) {
            known.push(host);
        }
    }
    let failed = |why: &Refusal| matches!(why, Refusal::Failed(_));
    refused.retain(|one| !ended_well || !failed(&one.why));
    if refused.is_empty() {
        if !ended_well && looks_disconnected(text) {
            push_line(text, GATE_NOTICE);
        }
        return;
    }
    let said: Vec<String> = refused.iter().map(ToString::to_string).collect();
    let help = if refused.iter().all(|one| failed(&one.why)) {
        ""
    } else {
        ". Only the user can allow more, in network_hosts of their own configuration"
    };
    push_line(text, &format!("[network: {}{help}]", said.join("; ")));
}

/// What the user answered about a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostAnswer {
    /// Not in this session.
    No,
    /// Nothing: nobody was there, or the turn was stopped.
    Unanswered,
    /// For this command.
    Once,
    /// For the rest of the session.
    Session,
}

/// Runs a call, and while its command fails for want of a host the user then
/// allows, runs it again. `ask` puts the question about one `host:port`.
pub fn run_asking(
    context: &ExecutionContext,
    arguments: &serde_json::Value,
    run: impl Fn(&ExecutionContext) -> Result<ToolOutput>,
    ask: impl Fn(&str) -> HostAnswer,
) -> Result<ToolOutput> {
    let starts = arguments.get("action").and_then(serde_json::Value::as_str) == Some("run");
    let Some(hosts) = context.hosts.as_ref().filter(|_| starts) else {
        return run(context);
    };
    let session = &hosts.session;
    let mut once = hosts.once.clone();
    let mut left = MOST_QUESTIONS;
    loop {
        let call = Arc::new(CallHosts::new(Arc::clone(session), once.clone()));
        let mut own = context.fork();
        own.hosts = Some(Arc::clone(&call));
        let output = run(&own)?;
        if !output.is_error || left == 0 {
            return Ok(output);
        }
        left = left.saturating_sub(1);
        let mut allowed = false;
        for (host, port) in call.undecided() {
            match ask(&format!("{host}:{port}")) {
                HostAnswer::No => session.decline(host, port),
                HostAnswer::Unanswered => return Ok(output),
                HostAnswer::Once => {
                    once.add_host(host, port);
                    allowed = true;
                }
                HostAnswer::Session => {
                    session.allow(host, port);
                    allowed = true;
                }
            }
        }
        // The first output is discarded: the next run is the call's result.
        if !allowed {
            return Ok(output);
        }
    }
}
