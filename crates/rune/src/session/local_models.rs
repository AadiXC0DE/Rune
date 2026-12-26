//! Models of a server on this computer or network: whether one has room for Rune, and
//! a copy with a longer window where Ollama serves it.

use rune_core::config::{Settings, account_of};
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_net::catalog::ModelMetadata;
use rune_term::footer::format_tokens;
use rune_term::input::KeyReader;

use super::SessionHost;
use super::screen::LiveSink;
use super::setup::{Keys, decide, meanwhile};
use crate::provider_setup;
use crate::served_window::COMFORTABLE_WINDOW;

/// The window a copy gets, unless its model was made for less.
const COPY_WINDOW: u64 = 65_536;

/// How long Ollama may take to write a copy. It shares the files of the model.
const COPY_WAIT: std::time::Duration = std::time::Duration::from_mins(1);

/// Whether a model is known to be loaded with less than Rune needs. What it was made for
/// says nothing of how a server loads it, and is not counted.
pub(super) fn is_tight(settings: &Settings, model: &ModelMetadata) -> bool {
    provider_setup::configured_base_url(settings)
        .is_some_and(|url| rune_net::transport::is_own_network_url(&url))
        && model
            .context_window
            .is_some_and(|window| window < COMFORTABLE_WINDOW)
}

/// Offers a copy with a longer window in place of a model that has too little room.
/// Returns the copy, or why there is none. `None` goes on with the model as it is.
pub(super) fn with_room(
    reader: &mut KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    settings: &Settings,
    paths: &Paths,
    model: &ModelMetadata,
) -> Result<Option<std::result::Result<ModelMetadata, String>>> {
    if account_of(settings.provider.as_str()) != "ollama" || !is_tight(settings, model) {
        return Ok(None);
    }
    let id = model.id.clone();
    let copy = rune_net::ollama::copy_name(&id, COPY_WINDOW);
    let words = format!(
        "{id} has {} of context here, too small for Rune. make a copy with {}, called {copy}? \
         it uses the same files and needs more memory",
        format_tokens(model.context_window.unwrap_or_default()),
        format_tokens(COPY_WINDOW),
    );
    let no = Keys::YesNo("no, use it as it is");
    if !decide(host, reader, out, &words, true, &no)? {
        return Ok(None);
    }
    let endpoint = provider_setup::configured_endpoint(settings, paths)?;
    let doing = [format!("making {copy}...")];
    let made = meanwhile(host, reader, out, &doing, move || {
        let client = rune_net::transport::agent();
        rune_net::ollama::copy_with_window(&client, &endpoint, &id, COPY_WINDOW, COPY_WAIT)
    })?;
    Ok(Some(match made {
        Some(Ok(copy)) => Ok(copy),
        Some(Err(err)) => Err(format!("no copy was made: {}", err.message())),
        None => Err(format!("stopped waiting for {copy}")),
    }))
}
