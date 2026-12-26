//! Signing in to a ChatGPT plan from inside a session.
//!
//! The browser does the asking, so all there is to show is what to do there.
//! The prompt stays alive meanwhile, and Escape stops waiting.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rune_core::config::Settings;
use rune_core::error::{Result, RuneError};

use super::screen::LiveSink;
use super::setup::{Asked, ask_provider, meanwhile};
use super::{SessionHost, Standing};
use crate::chatgpt::{account, sign_in};
use crate::provider_setup::Answer;

/// Signs in where nobody is yet, and asks for the plan's models.
///
/// A sign-in that the service no longer takes is made again once.
pub(super) fn ask(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    target: &Settings,
) -> Result<Asked> {
    let mut signed_in = false;
    loop {
        let (paths, mut asked) = (config.paths.clone(), target.clone());
        let doing = [format!("asking {} for its models...", target.provider)];
        let answer = meanwhile(host, reader, out, &doing, move || {
            let token = account::token(&paths, asked.provider.as_str())?;
            ask_provider(&mut asked, &paths, Some(&token))
        })?;
        let refused = match answer {
            None => return Ok(Asked::Back(None)),
            Some(Ok(Answer::Refused(err) | Answer::Unlisted(err)) | Err(err)) => err,
            Some(Ok(Answer::Silent(err))) => return Ok(Asked::Unreached(None, words(&err))),
            Some(Ok(answer)) => return Ok(Asked::Answered(None, Some(answer))),
        };
        if signed_in || !crate::chatgpt::needs_sign_in(&refused) {
            return Ok(Asked::Back(Some(words(&refused))));
        }
        if let Err(problem) = in_the_browser(reader, host, out, config, target)? {
            return Ok(Asked::Back(problem));
        }
        signed_in = true;
    }
}

/// Waits for the user to sign in, or says why that came to nothing.
fn in_the_browser(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    target: &Settings,
) -> Result<std::result::Result<(), Option<String>>> {
    let paths = config.paths.clone();
    let waiting = match sign_in::begin(&paths, target, false) {
        Ok(waiting) => waiting,
        Err(err) => return Ok(Err(Some(words(&err)))),
    };
    let doing = waiting.what_to_do();
    let stopped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stopped);
    let done = meanwhile(host, reader, out, &doing, move || {
        waiting.finish(&paths, &flag)
    });
    // Whatever ended the wait, an answer that comes later is not taken.
    stopped.store(true, Ordering::Relaxed);
    Ok(match done? {
        None => Err(None),
        Some(Err(err)) => Err(Some(words(&err))),
        Some(Ok(_)) => Ok(()),
    })
}

/// What went wrong and what helps, in words that hold inside a session.
pub(super) fn words(err: &RuneError) -> String {
    match err.hint().and_then(rune_net::error::hint_in_session) {
        Some(hint) => format!("{}; {hint}", err.message()),
        None => err.message().to_owned(),
    }
}
