/*
 * rune.h: run Rune sessions in process.
 *
 * The library hosts the same JSON-RPC 2.0 protocol server that `rune acp`
 * runs over stdio. A host opens a handle, registers a callback, and then
 * exchanges protocol messages: rune_send() delivers one message to the
 * server, and the callback receives every message the server writes. See the
 * Embedding section of the Rune README for the methods (initialize,
 * session/new, session/prompt, session/update, session/request_permission,
 * _rune/tool/call, _rune/session/steer, _rune/session/state,
 * _rune/session/fork).
 *
 * Strings are UTF-8 and NUL-terminated. Unless a function says otherwise, a
 * string passed to Rune is borrowed for the duration of the call only, and
 * Rune keeps no pointer to it.
 *
 * No Rust panic crosses this boundary. In a build that unwinds, a panic in an
 * entry point returns RUNE_ERR_PANIC (or NULL from rune_open); in a build
 * compiled to abort on panic, the process aborts instead.
 *
 * Thread safety: rune_send() and rune_set_callback() may be called from any
 * thread, including concurrently. rune_close() must not run concurrently with
 * any other call on the same handle, and the handle must not be used after it.
 */
#ifndef RUNE_H
#define RUNE_H

#ifdef __cplusplus
extern "C" {
#endif

/* Version of this interface; rune_abi_version() returns it. */
#define RUNE_ABI_VERSION 1

/* Return codes of the functions that return int. */
#define RUNE_OK 0
/* A required pointer argument was NULL. */
#define RUNE_ERR_NULL -1
/* A string argument was not valid UTF-8. */
#define RUNE_ERR_UTF8 -2
/* A string argument was not valid JSON. */
#define RUNE_ERR_JSON -3
/* The handle cannot do this now: no callback is set, the server has stopped,
 * the handle is closed, or the call came from inside the handle's own
 * callback where it would deadlock. */
#define RUNE_ERR_STATE -4
/* Rune panicked while handling the call. Close the handle. */
#define RUNE_ERR_PANIC -5

/* An open in-process server. Opaque. */
typedef struct RuneHandle RuneHandle;

/*
 * Receives one complete JSON-RPC message: a response to a host request, a
 * notification such as session/update, or a request to the host such as
 * session/request_permission or _rune/tool/call.
 *
 * `frame_json` is borrowed and valid only until the callback returns; copy it
 * to keep it. `user` is the pointer given to rune_set_callback().
 *
 * The callback runs on a Rune thread, never the host's calling thread, so it
 * and `user` must be safe to use from any thread. Calls for one handle never
 * overlap. The callback must not unwind (no C++ exception, no longjmp out of
 * it). Inside the callback the host may call rune_send() on any handle, for
 * example to answer a request, and may call rune_close() on its own handle;
 * rune_set_callback() on its own handle returns RUNE_ERR_STATE there.
 */
typedef void (*RuneCallback)(void *user, const char *frame_json);

/*
 * Starts a server. Returns a handle the caller owns and must release with
 * rune_close(), or NULL on failure, with the reason in rune_last_error().
 *
 * `options_json` is borrowed. It is one JSON object; unknown fields are
 * refused:
 *   "baseUrl"        string, required: endpoint base URL, such as
 *                    "https://host/v1".
 *   "apiKey"         string: credential sent to the endpoint; default "".
 *   "model"          string, required: model used unless a session sets one.
 *   "workspace"      string, required: absolute path of an existing
 *                    directory sessions run in when session/new names none.
 *   "mode"           "ask", "auto" or "full_access": permission mode;
 *                    default the server's.
 *   "dialect"        "chat_completions" (default), "responses", "anthropic"
 *                    or "gemini".
 *   "effort"         reasoning effort: "auto", "none", "minimal", "low",
 *                    "medium", "high" or "xhigh".
 *   "stateDir"       directory holding config, state and data (sessions,
 *                    logs); default the user's own Rune directories.
 *   "logFile"        file diagnostics are appended to; default standard
 *                    error. Protocol messages never go there.
 *   "instructions"   host instructions added to every turn.
 *   "contextWindow"  usable context size of the model, in tokens.
 *   "allowUnsandboxed"  whether commands may run on a machine without a
 *                    sandbox. On Windows they may unless this is false.
 *   "limits"         an object of limits by the names `rune limits` lists, each
 *                    a number or "off", such as {"max_agent_steps": 50}.
 */
RuneHandle *rune_open(const char *options_json);

/*
 * Sets the function every server message is delivered to, replacing any
 * earlier one; a NULL `callback` clears it, and messages written while no
 * callback is set are dropped. Set it before the first rune_send().
 *
 * When this returns, no call to the previous callback is in progress, so the
 * host may release the previous `user`. Rune keeps `callback` and `user`
 * until they are replaced or the handle is closed; it never frees `user`.
 *
 * Returns RUNE_OK, RUNE_ERR_NULL for a NULL handle, or RUNE_ERR_STATE.
 */
int rune_set_callback(RuneHandle *handle, RuneCallback callback, void *user);

/*
 * Hands one JSON-RPC message to the server: a host request, a notification,
 * or the host's answer to a request the server sent, matched by its "id".
 * `frame_json` is borrowed and copied before this returns. Its answer, if
 * any, arrives later through the callback.
 *
 * Returns RUNE_OK, RUNE_ERR_NULL, RUNE_ERR_UTF8, RUNE_ERR_JSON (not valid
 * JSON; nothing is sent), or RUNE_ERR_STATE (no callback is set, or the
 * server has stopped). A message that is valid JSON but not a valid request
 * is answered by the server with a JSON-RPC error, as over stdio, and so is
 * one of more than 8 MiB, under its own "id".
 */
int rune_send(RuneHandle *handle, const char *frame_json);

/*
 * Ends the server and frees the handle. A turn in progress is cancelled and
 * given a few seconds to stop. Messages written while closing still reach
 * the callback; once this returns the callback is never called again.
 *
 * Called from inside the handle's own callback, it stops deliveries at once
 * and returns without waiting; the server finishes in the background.
 *
 * NULL is ignored. The handle is invalid afterwards.
 */
void rune_close(RuneHandle *handle);

/*
 * Returns the message of the last failure on the calling thread, or NULL if
 * there was none. The caller owns the result and frees it with
 * rune_free_string(). A later success does not clear it.
 */
char *rune_last_error(void);

/*
 * Frees a string returned by rune_last_error(). NULL is ignored. Never pass
 * it a string Rune did not hand to the caller, such as the callback's frame
 * or rune_version()'s result.
 */
void rune_free_string(char *text);

/*
 * Returns the library version, such as "0.1.18". The string is static: do
 * not free it.
 */
const char *rune_version(void);

/* Returns RUNE_ABI_VERSION as the library was built. */
int rune_abi_version(void);

#ifdef __cplusplus
}
#endif

#endif /* RUNE_H */
