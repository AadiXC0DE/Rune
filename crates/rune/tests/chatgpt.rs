//! Using a ChatGPT plan by signing in, through the real binary and a stand-in
//! for the service: signing in, keeping and renewing it, the requests, their
//! failures and their cost, and signing out.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
#[path = "support/sign_in_service.rs"]
mod sign_in_service;
mod support;

use rune_testkit::routes::Reply;
use serde_json::{Value, json};
use sign_in_service::{
    Flaw, Home, SCOPE, Service, Waiting, calls, form, get, has_result, says, text,
};

#[test]
fn a_first_sign_in_registers_and_connects() {
    let service = Service::greeting();
    let home = Home::new(&service);
    let (output, asked) = home.signing_in(&service, &["connect", "chatgpt"]);
    let shown = text(&output);
    assert!(output.status.success(), "{shown}");

    // What the browser is sent to the service with, and nothing else.
    let redirect = &asked["redirect_uri"];
    let port = redirect
        .strip_prefix("http://127.0.0.1:")
        .and_then(|rest| rest.strip_suffix("/auth/callback"))
        .unwrap_or_else(|| panic!("{redirect}"));
    assert!(port.parse::<u16>().is_ok_and(|port| port > 0), "{port}");
    let mut names: Vec<&str> = asked.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "agent_name_hint",
            "client_id",
            "code_challenge",
            "code_challenge_method",
            "ext_agent_host_id",
            "nonce",
            "redirect_uri",
            "resource",
            "response_type",
            "scope",
            "state",
        ]
    );
    assert_eq!(asked["client_id"], "dynamic_agent_client");
    assert_eq!(asked["agent_name_hint"], "Rune");
    assert_eq!(asked["response_type"], "code");
    assert_eq!(asked["scope"], SCOPE);
    assert_eq!(asked["resource"], "https://api.openai.com/v1");
    assert_eq!(asked["code_challenge_method"], "S256");
    for fresh in ["state", "nonce", "code_challenge"] {
        assert_eq!(asked[fresh].len(), 43, "{fresh}");
    }
    assert_ne!(asked["state"], asked["nonce"]);

    // The code is exchanged under the registration that came back.
    let exchanged = form(&service.asked("/api/accounts/oauth/token")[0].body);
    assert_eq!(exchanged["client_id"], "oaiapp_registered-1");
    assert_eq!(&exchanged["redirect_uri"], redirect);
    assert_eq!(service.books().wrong, Vec::<String>::new());

    let stored = home.stored();
    assert_eq!(stored["client_id"], "oaiapp_registered-1");
    assert_eq!(stored["subject"], "subject-of-ada");
    assert_eq!(home.read("state/chatgpt-host"), asked["ext_agent_host_id"]);
    assert!(home.read("config.toml").contains("provider = \"chatgpt\""));

    // Every word is for the user, and no secret is among them.
    assert!(
        shown.contains("signed in to ChatGPT as ada@example.com"),
        "{shown}"
    );
    assert!(shown.contains("model     gpt-6.1-sol"), "{shown}");
    assert!(
        shown.contains("https://chatgpt.com/settings/usage"),
        "{shown}"
    );
    for token in &service.books().tokens {
        assert!(!shown.contains(token), "{shown}");
    }

    let answer = home.works(&["ask", "hello"]);
    assert!(answer.contains("Hello from the plan."), "{answer}");
}

#[test]
fn signing_in_again_goes_on_under_the_same_registration() {
    let service = Service::greeting();
    let home = Home::new(&service);
    let (_, first) = home.signing_in(&service, &["connect", "chatgpt"]);
    // Connecting again while signed in needs no browser, for a program too.
    let again = home.works(&["connect", "chatgpt", "--json"]);
    let again: Value = serde_json::from_str(&again).expect("json");
    assert_eq!(again["provider"], "chatgpt");
    assert_eq!(again["model"], "gpt-6.1-sol");

    assert!(
        home.works(&["auth", "logout", "chatgpt"])
            .contains("signed out of ChatGPT")
    );
    let (output, second) = home.signing_in(&service, &["connect", "chatgpt"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        text(&output).contains("Sign in as ada@example.com"),
        "{output:?}"
    );
    assert_eq!(second["client_id"], "oaiapp_registered-1");
    assert_eq!(second["ext_agent_host_id"], first["ext_agent_host_id"]);
    assert!(!second.contains_key("agent_name_hint"));
    for fresh in ["state", "nonce", "code_challenge"] {
        assert_ne!(first[fresh], second[fresh], "{fresh}");
    }
}

#[test]
fn an_answer_that_is_not_as_it_must_be_stores_nothing() {
    for (flaw, said) in [
        (
            Flaw::Declined,
            "you did not allow Rune to use your ChatGPT plan",
        ),
        (Flaw::State, "from another sign-in"),
        (Flaw::NoRegistration, "did not register Rune"),
        (Flaw::Nonce, "belongs to another sign-in"),
        (Flaw::Audience, "made for another program"),
        (Flaw::Issuer, "comes from someone else"),
        (Flaw::Signature, "its signature is wrong"),
        (Flaw::UnknownKey, "signed with an unknown key"),
        (Flaw::Expired, "it has expired"),
        (Flaw::Scope, "not allowed to use the plan"),
    ] {
        let service = Service::greeting();
        service.books().flaw = Some(flaw);
        let home = Home::new(&service);
        let (output, _) = home.signing_in(&service, &["connect", "chatgpt"]);
        let shown = text(&output);
        assert!(!output.status.success(), "{flaw:?}: {shown}");
        assert!(shown.contains(said), "{flaw:?}: {shown}");
        assert!(shown.contains("nothing was stored"), "{flaw:?}: {shown}");
        assert!(!home.path("state/chatgpt.json").exists(), "{flaw:?}");
        assert!(!home.read("config.toml").contains("chatgpt"), "{flaw:?}");
        if matches!(flaw, Flaw::Declined | Flaw::State | Flaw::NoRegistration) {
            assert!(
                service.asked("/api/accounts/oauth/token").is_empty(),
                "{flaw:?}"
            );
        }
        assert!(service.asked("/v1/models").is_empty(), "{flaw:?}");
        for token in &service.books().tokens {
            assert!(!shown.contains(token), "{flaw:?}: {shown}");
        }
    }
}

#[test]
fn another_registration_or_account_does_not_replace_the_one_there_is() {
    let service = Service::greeting();
    let home = Home::new(&service);
    home.sign_in(&service);
    home.works(&["auth", "logout", "chatgpt"]);
    let before = home.stored();

    service.books().flaw = Some(Flaw::OtherRegistration);
    let (output, _) = home.signing_in(&service, &["connect", "chatgpt"]);
    assert!(!output.status.success());
    assert!(
        text(&output).contains("another registration of Rune"),
        "{output:?}"
    );
    assert_eq!(home.stored(), before);

    service.books().flaw = None;
    service.books().user = "grace".to_owned();
    let (output, _) = home.signing_in(&service, &["connect", "chatgpt"]);
    let shown = text(&output);
    assert!(!output.status.success());
    assert!(
        shown.contains("signed in as grace@example.com, and Rune was used with ada@example.com"),
        "{shown}"
    );
    assert_eq!(home.stored(), before);

    // The way that message names.
    assert!(
        shown.contains("rune connect chatgpt --new-account"),
        "{shown}"
    );
    let (output, asked) = home.signing_in(&service, &["connect", "chatgpt", "--new-account"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(asked["client_id"], "dynamic_agent_client");
    assert_eq!(home.stored()["subject"], "subject-of-grace");
    assert_eq!(home.stored()["client_id"], "oaiapp_registered-2");

    // An account that is replaced while signed in is signed out.
    service.books().user = "ada".to_owned();
    let left = home.stored()["tokens"]["refresh_token"].clone();
    let (output, _) = home.signing_in(&service, &["connect", "chatgpt", "--new-account"]);
    assert!(output.status.success(), "{output:?}");
    let books = service.books();
    let revoked = books.revoked.last().expect("revoked");
    assert_eq!(json!(revoked["token"]), left);
    assert_eq!(revoked["client_id"], "oaiapp_registered-2");
}

#[test]
fn the_listener_takes_one_answer_and_only_at_its_own_address() {
    let service = Service::greeting();
    let home = Home::new(&service);
    let mut waiting = Waiting::start(home.command(&["connect", "chatgpt"]));
    let address = waiting.address();
    let host = address
        .trim_start_matches("http://")
        .split('/')
        .next()
        .expect("host");

    // Something that connects and says nothing, an icon, and a guess.
    let silent = std::net::TcpStream::connect(host).expect("connected");
    for path in ["/favicon.ico", "/", "/auth/callback/more"] {
        let (head, _) = get(&format!("http://{host}{path}"));
        assert!(head.starts_with("HTTP/1.1 404"), "{path}: {head}");
    }
    drop(silent);

    let (_, page) = service.browser(&address);
    assert!(page.contains("You are signed in"), "{page}");
    let output = waiting.finish();
    assert!(output.status.success(), "{output:?}");
    assert!(
        std::net::TcpStream::connect(host).is_err(),
        "still listening"
    );
}

#[test]
fn over_ssh_the_way_in_is_explained() {
    let service = Service::greeting();
    let home = Home::new(&service);
    let mut command = home.command(&["connect", "chatgpt"]);
    command
        .env("SSH_CONNECTION", "203.0.113.5 50000 198.51.100.7 2222")
        .env("USER", "ada");
    let mut waiting = Waiting::start(command);
    let address = waiting.address();
    service.browser(&address);
    let shown = text(&waiting.finish());
    let port = address
        .trim_start_matches("http://127.0.0.1:")
        .split('/')
        .next()
        .expect("port")
        .to_owned();
    let tunnel = format!("ssh -N -L {port}:127.0.0.1:{port} -p 2222 ada@198.51.100.7");
    assert!(shown.contains(&tunnel), "{shown}");
}

#[test]
fn processes_that_renew_at_once_do_it_once() {
    let service = Service::greeting();
    let home = Home::new(&service);
    home.sign_in(&service);
    home.run_out();
    let children: Vec<_> = (0..3)
        .map(|_| {
            home.command(&["ask", "hello"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("rune")
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().expect("ended");
        assert!(output.status.success(), "{output:?}");
    }
    assert_eq!(service.books().refreshes, 1);
    // What is stored is the newest, and works.
    home.run_out();
    home.works(&["ask", "hello"]);
    assert_eq!(service.books().refreshes, 2);

    let asked = form(
        &service
            .asked("/api/accounts/oauth/token")
            .last()
            .expect("renewed")
            .body,
    );
    let names: Vec<&str> = asked.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        ["client_id", "grant_type", "refresh_token", "resource"]
    );
    assert_eq!(asked["client_id"], "oaiapp_registered-1");
}

#[test]
fn a_sign_in_that_cannot_be_renewed_asks_for_another() {
    let service = Service::greeting();
    let home = Home::new(&service);
    home.configure("[limits]\nprovider_max_attempts = 1\n");
    home.sign_in(&service);

    // A fault of the service ends nothing: neither the token at hand, while it
    // lasts, nor the sign-in.
    service.books().refuse_refresh = Some((503, json!({"error": "temporarily_unavailable"})));
    let soon = json!(jiff_seconds() + 120);
    home.alter(|stored| stored["tokens"]["expires_at"] = soon.clone());
    home.works(&["ask", "hello"]);
    assert!(service.books().refreshes >= 1);
    home.run_out();
    let output = home.run(&["ask", "hello"]);
    assert!(!output.status.success());
    assert!(
        text(&output).contains("you are not signed out"),
        "{output:?}"
    );
    assert!(home.stored()["tokens"].is_object());

    // The end of it does, and the registration stays.
    service.books().refuse_refresh =
        Some((400, json!({"error": {"code": "refresh_token_expired"}})));
    let output = home.run(&["ask", "hello"]);
    let shown = text(&output);
    assert!(!output.status.success());
    assert!(shown.contains("no longer signed in to ChatGPT"), "{shown}");
    assert!(shown.contains("rune connect chatgpt"), "{shown}");
    let stored = home.stored();
    assert_eq!(stored.get("tokens"), None, "{stored}");
    assert_eq!(stored["client_id"], "oaiapp_registered-1");
    let refreshes = service.books().refreshes;
    let output = home.run(&["ask", "hello"]);
    assert!(
        text(&output).contains("you are not signed in to ChatGPT"),
        "{output:?}"
    );
    assert_eq!(service.books().refreshes, refreshes, "asked again in vain");
    let output = home.run(&["connect", "chatgpt", "--json"]);
    assert!(!output.status.success(), "a program is never asked");

    service.books().refuse_refresh = None;
    let (output, asked) = home.signing_in(&service, &["connect", "chatgpt"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(asked["client_id"], "oaiapp_registered-1");
}

/// Seconds since 1970.
fn jiff_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

#[test]
fn a_request_holds_what_the_documentation_allows() {
    let service = Service::start(|body, _| {
        if has_result(body) {
            says("Read it.")
        } else {
            calls("read_file", &json!({"path": "words.txt"}))
        }
    });
    let home = Home::new(&service);
    home.sign_in(&service);
    let answer = home.works(&["ask", "--effort", "high", "read words.txt"]);
    assert!(answer.contains("Read it."), "{answer}");

    let bodies = service.bodies();
    assert_eq!(bodies.len(), 2);
    let mut names: Vec<&str> = bodies[0]
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "include",
            "input",
            "instructions",
            "model",
            "parallel_tool_calls",
            "prompt_cache_key",
            "reasoning",
            "store",
            "stream",
            "tool_choice",
            "tools",
        ]
    );
    for body in &bodies {
        assert_eq!(body["model"], "gpt-6.1-sol");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["tools"].as_array().map(Vec::len), Some(1));
        assert_eq!(body["tools"][0]["type"], "namespace");
        assert_eq!(body["tools"][0]["name"], "rune");
    }
    // The reasoning goes back as it came, before the call it led to.
    let items = bodies[1]["input"].as_array().expect("items");
    let at = items
        .iter()
        .position(|item| item["type"] == "reasoning")
        .expect("reasoning kept");
    assert_eq!(items[at]["encrypted_content"], "sealed-thought");
    assert_eq!(items[at + 1]["type"], "function_call");
    assert_eq!(items[at + 1]["name"], "read_file");
    assert_eq!(items[at + 1]["namespace"], "rune");
    assert_eq!(items[at + 2]["type"], "function_call_output");
    assert_eq!(service.books().wrong, Vec::<String>::new());
}

/// The items of a request without the reasoning, which only the model that wrote
/// it gets back.
fn said(body: &Value) -> Vec<Value> {
    let items = body["input"].as_array().expect("items");
    let said = items.iter().filter(|item| item["type"] != "reasoning");
    said.cloned().collect()
}

#[test]
fn a_newer_model_reads_its_instructions_first_and_every_request_extends_the_last() {
    let service = Service::start(|body, _| {
        if has_result(body) {
            says("Read it.")
        } else {
            calls("read_file", &json!({"path": "words.txt"}))
        }
    });
    let home = Home::new(&service);
    home.sign_in(&service);
    std::fs::write(home.path("project/AGENTS.md"), "Always say PLEASE.\n").expect("file");
    home.works(&["ask", "--model", "gpt-6.2-sol", "read words.txt"]);
    let session = std::fs::read_dir(home.path("state/sessions"))
        .expect("sessions")
        .map(|entry| entry.expect("session").file_name())
        .next()
        .expect("a session");
    let session = session.to_str().expect("utf8");
    for (model, prompt) in [
        ("gpt-6.2-sol", "again"),
        ("gpt-6.3-astra", "newer"),
        ("gpt-6.1-sol", "older"),
        ("gpt-6.2-sol", "and back"),
    ] {
        home.works(&["ask", "--resume", session, "--model", model, prompt]);
    }

    let bodies = service.bodies();
    let models: Vec<&str> = bodies
        .iter()
        .map(|body| body["model"].as_str().expect("model"))
        .collect();
    assert_eq!(
        models,
        [
            "gpt-6.2-sol",
            "gpt-6.2-sol",
            "gpt-6.2-sol",
            "gpt-6.3-astra",
            "gpt-6.1-sol",
            "gpt-6.2-sol",
        ]
    );
    let first = &bodies[0]["input"][0];
    assert_eq!(first["role"], "developer");
    let instructions = &first["content"][0]["text"];
    assert!(instructions.to_string().contains("Always say PLEASE."));
    for body in &bodies {
        assert_eq!(body["tools"], bodies[0]["tools"]);
        if body["model"] == "gpt-6.1-sol" {
            assert_eq!(&body["instructions"], instructions);
            assert_eq!(body["input"][0]["role"], "user");
        } else {
            assert_eq!(body.get("instructions"), None);
            assert_eq!(&body["input"][0], first);
        }
    }
    // The same model gets back exactly what it was sent, and more. Another one
    // the same without the reasoning, which it could not read.
    for pair in bodies[..3].windows(2) {
        let (before, after) = (&pair[0]["input"], &pair[1]["input"]);
        let before = before.as_array().expect("items");
        assert!(after.as_array().expect("items").starts_with(before));
    }
    let mut before = said(&bodies[2]);
    for body in &bodies[3..] {
        let mut now = said(body);
        if body["model"] == "gpt-6.1-sol" {
            now.insert(0, first.clone());
        }
        assert!(now.starts_with(&before), "{now:?}");
        before = now;
    }
    assert_eq!(service.books().wrong, Vec::<String>::new());
}

#[test]
fn a_base_url_does_not_take_the_token_elsewhere() {
    let service = Service::greeting();
    let home = Home::new(&service);
    home.sign_in(&service);
    let elsewhere = Service::greeting();
    let config = home.read("config.toml");
    let line = config
        .lines()
        .find(|line| line.starts_with("base_url"))
        .expect("written down");
    let moved = config.replace(
        line,
        &format!("base_url = \"{}/v1\"", elsewhere.server.address()),
    );
    std::fs::write(home.path("config.toml"), moved).expect("configuration");
    home.works(&["ask", "hello"]);
    assert_eq!(elsewhere.server.lines(), Vec::<String>::new());
    let output = home.run(&["connect", "chatgpt", "--url", &elsewhere.server.address()]);
    assert!(!output.status.success());
    assert!(
        text(&output).contains("OpenAI's own address only"),
        "{output:?}"
    );
}

#[test]
fn a_limit_says_so_before_and_inside_an_answer() {
    let refusal = json!({
        "code": "subscription_sharing_usage_limit_exceeded",
        "message": "Usage limit reached.",
    });
    let inside = json!({"type": "response.failed", "response": {
        "status": "failed", "error": refusal,
    }});
    let started = json!({"type": "response.output_text.delta", "delta": "I will"});
    for reply in [
        Reply::error(429, &json!({"error": refusal})),
        Reply::events(&[started, inside]),
    ] {
        let service = Service::start(move |_, _| reply.clone());
        let home = Home::new(&service);
        home.sign_in(&service);
        let output = home.run(&["ask", "hello"]);
        let shown = text(&output);
        assert_eq!(output.status.code(), Some(1), "{shown}");
        assert_eq!(
            service.bodies().len(),
            1,
            "a used up plan is not asked again"
        );
        assert!(
            shown.contains("https://chatgpt.com/settings/usage"),
            "{shown}"
        );
        assert!(!shown.contains("resets"), "{shown}");
        assert!(!shown.contains("add credit"), "{shown}");

        // Another connected provider is offered, as with any limit.
        rune_core::paths::write_private(
            camino::Utf8Path::from_path(&home.path("state/connections.json")).expect("utf8"),
            &json!({"version": 1, "providers": {"second": {
                "base_url": "http://127.0.0.1:9/v1", "anonymous": true, "models": [{"id": "small"}],
            }}})
            .to_string(),
        )
        .expect("connections");
        let shown = text(&home.run(&["ask", "hello"]));
        assert!(shown.contains("--provider second --model small"), "{shown}");
    }
}

#[test]
fn every_documented_failure_has_its_own_words() {
    for (status, body, said, sent) in [
        (
            403,
            json!({"error": {"code": "subscription_sharing_user_not_eligible", "message": "No."}}),
            "may not be used by other programs",
            1,
        ),
        (
            400,
            json!({"error": {"code": "subscription_sharing_unsupported_capability", "message": "No.", "param": "tools"}}),
            "may do, or an API key (refused: `tools`)",
            1,
        ),
        (
            403,
            json!({"error": {"code": "subscription_sharing_route_not_supported", "message": "No."}}),
            "does not take this kind of request",
            1,
        ),
        (
            403,
            json!({"error": {"code": "chatpass_v2_scope_not_authorized", "message": "No."}}),
            "not given permission to use your ChatGPT plan",
            1,
        ),
        (
            401,
            json!({"error": {"code": "subscription_sharing_invalid_user", "message": "No."}}),
            "run `rune connect chatgpt` to sign in again",
            1,
        ),
        (
            401,
            json!({"detail": "Unauthorized"}),
            "run `rune connect chatgpt` to sign in again",
            1,
        ),
        (
            403,
            json!({"detail": "Region"}),
            "the country it came from",
            1,
        ),
    ] {
        let reply = Reply::error(status, &body);
        let service = Service::start(move |_, _| reply.clone());
        let home = Home::new(&service);
        home.sign_in(&service);
        let output = home.run(&["ask", "hello"]);
        let shown = text(&output);
        assert!(!output.status.success(), "{shown}");
        assert!(shown.contains(said), "{body}: {shown}");
        assert!(!shown.contains("fix the exported key"), "{body}: {shown}");
        assert_eq!(service.bodies().len(), sent, "{body}");
        assert!(home.stored()["tokens"].is_object(), "{body}: signed out");
    }
}

#[test]
fn the_plan_covers_a_request_and_no_price_does() {
    let service = Service::greeting();
    let home = Home::new(&service);
    home.sign_in(&service);
    let config = home.read("config.toml");
    // Prices of the same model with a key are known here, and do not count.
    std::fs::write(
        home.path("config.toml"),
        format!("{config}\n[models.openai]\nid = \"gpt-6.1-sol\"\nprices = {{ input = 1000000, output = 1000000 }}\n[limits]\nsession_spend_cents = 1\n"),
    )
    .expect("configuration");

    let output = home.run(&["ask", "--json", "hello"]);
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).expect("json");
    assert_eq!(result.get("cost_usd"), None, "{result}");
    assert_eq!(result.get("unpriced_requests"), None, "{result}");
    assert_eq!(result["plan_requests"], 1, "{result}");
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        said.contains("session_spend_cents does not apply to chatgpt"),
        "{said}"
    );

    let usage = home.works(&["usage"]);
    assert!(
        usage.contains("Cost:     covered by your ChatGPT plan"),
        "{usage}"
    );
    assert!(!usage.contains('$'), "{usage}");

    let output = home.run(&["ask", "--max-cost", "0.50", "hello"]);
    assert!(!output.status.success());
    assert!(
        text(&output).contains("does not apply to a ChatGPT plan"),
        "{output:?}"
    );
    assert_eq!(service.bodies().len(), 1, "nothing was sent for it");
}

#[test]
fn signing_out_ends_it_at_the_service_and_here() {
    let service = Service::greeting();
    let home = Home::new(&service);
    home.sign_in(&service);
    let refresh = home.stored()["tokens"]["refresh_token"].clone();
    // Also while another provider is in use.
    let output = home
        .command(&["auth", "logout", "chatgpt"])
        .env("RUNE_PROVIDER", "openai")
        .output()
        .expect("rune");
    assert_eq!(text(&output).trim(), "signed out of ChatGPT");
    {
        let books = service.books();
        let revoked = &books.revoked[0];
        assert_eq!(json!(revoked["token"]), refresh);
        assert_eq!(revoked["token_type_hint"], "refresh_token");
        assert_eq!(revoked["client_id"], "oaiapp_registered-1");
        let kept = home.read("state/chatgpt.json");
        assert!(
            books.tokens.iter().all(|token| !kept.contains(token)),
            "{kept}"
        );
    }
    assert!(
        home.works(&["auth", "logout", "chatgpt"])
            .contains("not signed in")
    );
    assert!(home.works(&["auth"]).contains("not signed in"));

    home.sign_in(&service);
    service.books().deaf_to_revocation = true;
    let shown = home.works(&["auth", "logout", "chatgpt"]);
    assert!(
        shown.contains("signed out of ChatGPT on this machine"),
        "{shown}"
    );
    assert!(
        shown.contains("disconnect Rune in ChatGPT's settings"),
        "{shown}"
    );
    assert_eq!(home.stored().get("tokens"), None);
}

#[test]
fn a_second_account_is_kept_beside_the_first() {
    let service = Service::greeting();
    let home = Home::new(&service);
    home.sign_in(&service);
    let first = home.stored();
    // The browser still knows the first one, which is worth a word.
    let connect = ["connect", "chatgpt", "--as", "work"];
    let (output, asked) = home.signing_in(&service, &connect);
    let shown = text(&output);
    assert!(output.status.success(), "{shown}");
    assert_eq!(asked["client_id"], "dynamic_agent_client");
    assert_eq!(home.read("state/chatgpt-host"), asked["ext_agent_host_id"]);
    assert!(
        shown.contains("signed in to ChatGPT as ada@example.com, as chatgpt is"),
        "{shown}"
    );
    service.books().user = "grace".to_owned();
    let again = ["connect", "chatgpt@work", "--new-account"];
    let (output, _) = home.signing_in(&service, &again);
    let shown = text(&output);
    assert!(output.status.success(), "{shown}");
    assert!(shown.contains("connected chatgpt@work"), "{shown}");
    assert!(
        shown.contains("signed in to ChatGPT as grace@example.com\n"),
        "{shown}"
    );
    assert_eq!(home.stored(), first, "the first is as it was");
    // Each request carries the token of its own.
    let token = |stored: &str| -> String {
        let stored: Value = serde_json::from_str(&home.read(stored)).expect("a sign-in");
        let token = stored["tokens"]["access_token"].as_str().expect("a token");
        format!("Bearer {token}")
    };
    let work = "state/chatgpt-accounts/chatgpt@work.json";
    let (first, second) = (token("state/chatgpt.json"), token(work));
    assert_ne!(first, second);
    home.works(&["ask", "--provider", "chatgpt", "hello"]);
    let shown = home.works(&["ask", "--provider", "chatgpt@work", "hello"]);
    assert!(shown.contains("Hello from the plan."), "{shown}");
    let sent: Vec<String> = service
        .asked("/v1/responses")
        .iter()
        .map(|asked| asked.header("authorization").unwrap_or_default().to_owned())
        .collect();
    assert_eq!(sent, [first, second]);
    let usage = home.works(&["usage"]);
    assert!(
        usage.contains("chatgpt@work: 1 requests")
            && usage.contains("covered by your ChatGPT plan"),
        "{usage}"
    );
    let shown = home.works(&["auth"]);
    assert!(
        shown.contains("signed in as grace@example.com")
            && shown.contains("chatgpt  signed in as ada@example.com"),
        "{shown}"
    );
    assert_eq!(
        home.works(&["auth", "logout", "chatgpt@work"]).trim(),
        "signed out of ChatGPT (chatgpt@work)"
    );
    assert!(!home.read(work).contains("plan.refresh"));
    let output = home.run(&["ask", "--provider", "chatgpt@work", "hello"]);
    assert!(!output.status.success());
    assert!(
        text(&output).contains("rune connect chatgpt@work"),
        "{output:?}"
    );
    home.works(&["ask", "--provider", "chatgpt", "hello"]);
    assert_eq!(service.books().wrong, Vec::<String>::new());
}
#[test]
fn no_token_is_shown_logged_sent_or_given_to_a_command() {
    // The command prints its whole environment and then the file itself.
    let (shell, command) = if cfg!(windows) {
        (
            "powershell",
            "Get-ChildItem env: | ForEach-Object { $_.Name + '=' + $_.Value }; Get-Content -Raw ../state/chatgpt.json",
        )
    } else {
        ("sh", "env; cat ../state/chatgpt.json")
    };
    let service = Service::start(move |body, _| {
        if has_result(body) {
            says("Done.")
        } else {
            calls("shell", &json!({"command": command}))
        }
    });
    let home = Home::new(&service);
    home.sign_in(&service);
    home.run_out();
    let output = home
        .command(&[
            "ask",
            "--json",
            "--permission-mode",
            "full-access",
            "--trace",
            "trace",
            "run it",
        ])
        .env("RUNE_SHELL", shell)
        .output()
        .expect("rune");
    let mut places = vec![("the output".to_owned(), text(&output))];
    let sent = &service.bodies()[1];
    let result = sent["input"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("a result")
        .to_string();
    // A sandbox hides the file. Without one its rest came through, so the command
    // did read it.
    let hidden = ["No such file", "Operation not permitted"]
        .iter()
        .any(|why| result.contains(&format!("chatgpt.json: {why}")));
    if !hidden {
        assert!(result.contains("oaiapp_registered-1"), "{result}");
        assert!(result.contains("[redacted credential]"), "{result}");
    }
    places.push(("a request".to_owned(), sent.to_string()));
    let mut folders = vec![home.root.path().to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("folder") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                folders.push(path);
            } else if !path.ends_with("chatgpt.json") {
                let bytes = std::fs::read(&path).unwrap_or_default();
                let held = String::from_utf8_lossy(&bytes).into_owned();
                places.push((path.display().to_string(), held));
            }
        }
    }
    assert!(
        places.iter().any(|(name, _)| name.contains("trace")),
        "no trace was written"
    );
    assert!(
        places.iter().any(|(name, _)| name.contains("sessions")),
        "no session was written"
    );
    let books = service.books();
    assert!(books.tokens.len() >= 5, "{}", books.tokens.len());
    for (name, held) in &places {
        for token in &books.tokens {
            assert!(!held.contains(token.as_str()), "a token is in {name}");
        }
    }
}

#[test]
fn both_ways_to_the_same_vendor_are_connected_at_once() {
    let service = Service::greeting();
    let home = Home::new(&service);
    home.sign_in(&service);
    // Offline, so that the made-up key goes nowhere: the stand-in is on this
    // machine and is still asked, the other provider shows what it had.
    let config = home.read("config.toml");
    std::fs::write(
        home.path("config.toml"),
        format!("offline = true\n{config}"),
    )
    .expect("configuration");
    let mut known: Value =
        serde_json::from_str(&home.read("state/connections.json")).expect("connections");
    known["providers"]["openai"] = json!({"models": [{"id": "gpt-6.3-astra"}]});
    rune_core::paths::write_private(
        camino::Utf8Path::from_path(&home.path("state/connections.json")).expect("utf8"),
        &known.to_string(),
    )
    .expect("connections");
    let shown = session(
        &home,
        &[("OPENAI_API_KEY", "with-a-key")],
        "/model\n/budget 1\nhello\n/cost\n/exit\n",
    );
    let row = |model: &str| {
        shown
            .lines()
            .find(|line| line.contains(model) && line.contains("context"))
            .unwrap_or_else(|| panic!("{model} is not listed: {shown}"))
    };
    for (model, provider, planned) in [
        ("gpt-6.2-sol", "chatgpt", true),
        ("gpt-6.3-astra", "openai", false),
    ] {
        assert!(row(model).contains(provider), "{shown}");
        assert_eq!(row(model).contains("your ChatGPT plan"), planned, "{shown}");
    }
    assert!(shown.contains("the budget does not apply"), "{shown}");
    assert!(shown.contains("Hello from the plan."), "{shown}");
    assert!(
        shown.contains("covered by your ChatGPT plan this session"),
        "{shown}"
    );
    assert!(!shown.contains("$0"), "{shown}");
    // The key is for the other provider, whose requests it stays with.
    let asked = service.asked("/v1/responses");
    let token = asked[0].header("authorization").expect("authorization");
    assert!(!token.contains("with-a-key"));
}

/// Types lines into a session that reads whole lines, and returns what it
/// showed.
fn session(home: &Home, variables: &[(&str, &str)], lines: &str) -> String {
    use std::io::Write as _;
    let mut child = home
        .command(&["--accessible"])
        .envs(variables.iter().copied())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("rune");
    let mut input = child.stdin.take().expect("input");
    input.write_all(lines.as_bytes()).expect("typed");
    drop(input);
    text(&child.wait_with_output().expect("ended"))
}

#[test]
fn a_session_moves_to_the_plan_once_the_browser_is_done() {
    use std::io::Write as _;
    let service = Service::greeting();
    let home = Home::new(&service);
    // Somewhere else to begin with: without a terminal nothing opens unconnected.
    home.configure(&format!(
        "provider = 'chat_completions'\nbase_url = '{}/elsewhere'\nanonymous = true\n\
         [models]\nchat_completions = 'before'\n",
        service.server.address()
    ));
    let (mut waiting, mut input) = Waiting::with_input(home.command(&["--accessible"]));
    input
        .write_all(b"/connect chatgpt\ny\nwhat is new\n")
        .expect("typed");
    let address = waiting.address();
    service.browser(&address);
    drop(input);
    let shown = text(&waiting.finish());
    assert!(
        shown.contains("signed in to ChatGPT as ada@example.com"),
        "{shown}"
    );
    assert!(shown.contains("this session uses gpt-6.1-sol"), "{shown}");
    assert!(shown.contains("Hello from the plan."), "{shown}");
    let sent = service.bodies();
    assert_eq!(sent.len(), 1, "{shown}");
    assert!(
        sent[0]["input"].to_string().contains("what is new"),
        "{sent:?}"
    );
}

/// A session with keys and a screen, in the console of Windows.
#[cfg(windows)]
mod console {
    use super::*;
    use crate::support::conpty::ConPty;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(30);

    fn see(console: &mut ConPty, what: &str) -> String {
        console
            .wait_for(what, WAIT)
            .unwrap_or_else(|message| panic!("{message}"))
    }

    fn submit(console: &mut ConPty, line: &str) {
        console.write(line.as_bytes()).expect("typed");
        see(console, &format!("> {line}"));
        std::thread::sleep(Duration::from_millis(300));
        console.write(b"\r").expect("enter");
    }

    fn start(home: &Home) -> ConPty {
        let command = home.command(&[]);
        let mut variables: Vec<(String, String)> = command
            .get_envs()
            .filter_map(|(name, value)| {
                Some((name.to_str()?.to_owned(), value?.to_str()?.to_owned()))
            })
            .collect();
        variables.push(("NO_COLOR".to_owned(), "1".to_owned()));
        let variables: Vec<(&str, &str)> = variables
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        ConPty::spawn(
            &[env!("CARGO_BIN_EXE_rune")],
            &variables,
            &home.path("project"),
            100,
            30,
        )
        .expect("the console starts")
    }

    /// The address under the prompt.
    fn address(screen: &str) -> String {
        screen
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("http://127.0.0.1:"))
            .unwrap_or_else(|| panic!("no address:\n{screen}"))
            .to_owned()
    }

    /// Takes the third row of the list of providers.
    fn choose(console: &mut ConPty) {
        see(console, "> anthropic");
        for row in ["> openai", "> chatgpt"] {
            console.write(b"\x1b[B").expect("down");
            see(console, row);
        }
        console.write(b"\r").expect("enter");
    }

    #[test]
    fn a_message_typed_first_is_answered_after_signing_in() {
        let service = Service::greeting();
        let home = Home::new(&service);
        let mut console = start(&home);
        see(&mut console, "connect a model to start");
        see(
            &mut console,
            "chatgpt      a ChatGPT Plus or Pro plan: Continue with ChatGPT",
        );
        submit(&mut console, "what is new");
        see(&mut console, "your message is kept");
        choose(&mut console);

        // Leaving it is possible at any time, and then nobody can sign in.
        let screen = see(&mut console, "http://127.0.0.1:");
        let left = address(&screen);
        console.write(b"\x1b").expect("escape");
        see(&mut console, "your message is kept");
        console
            .wait_until("the wait to end", WAIT, |screen| !screen.contains(&left))
            .unwrap_or_else(|message| panic!("{message}"));
        let host = left
            .trim_start_matches("http://")
            .split('/')
            .next()
            .expect("host")
            .to_owned();
        let deadline = std::time::Instant::now() + WAIT;
        while std::net::TcpStream::connect(&host).is_ok() {
            assert!(std::time::Instant::now() < deadline, "still listening");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!home.path("state/chatgpt.json").exists());

        // The mark is still on what was left.
        see(&mut console, "> chatgpt");
        console.write(b"\r").expect("enter");
        see(&mut console, "esc stops waiting");
        let screen = see(&mut console, "http://127.0.0.1:");
        service.browser(&address(&screen));
        // Each is waited for: a slow console draws them one after the other.
        for shown in [
            "Hello from the plan.",
            "signed in to ChatGPT as ada@example.com",
            "ChatGPT plan",
        ] {
            see(&mut console, shown);
        }
        let sent = service.bodies();
        assert!(
            sent[0]["input"].to_string().contains("what is new"),
            "{sent:?}"
        );

        submit(&mut console, "/model");
        see(&mut console, "your ChatGPT plan");
    }
}

#[test]
fn an_editor_session_outlives_its_first_token() {
    let service = Service::start(|body, _| {
        if has_result(body) {
            says("Read it.")
        } else {
            calls("read_file", &json!({"path": "words.txt"}))
        }
    });
    let home = Home::new(&service);
    home.sign_in(&service);
    let mut editor = editor::Editor::over(home.command(&["acp"]));
    let session = editor.open(&home.path("project"));
    editor.prompt(3, &session);
    home.run_out();
    editor.prompt(4, &session);
    let said = editor.text("agent_message_chunk");
    assert_eq!(said.matches("Read it.").count(), 2, "{said}");
    assert_eq!(service.books().refreshes, 1);
    assert_eq!(service.books().wrong, Vec::<String>::new());
}

#[test]
fn doctor_and_auth_name_the_account() {
    let service = Service::greeting();
    let home = Home::new(&service);
    home.sign_in(&service);
    let shown = home.works(&["auth"]);
    assert!(shown.contains("signed in as ada@example.com"), "{shown}");
    let shown = text(&home.run(&["doctor"]));
    assert!(
        shown.contains("sign-in accepted, model gpt-6.1-sol listed"),
        "{shown}"
    );
    let shown = home.works(&["models"]);
    assert!(
        shown.contains("gpt-6.2-sol") && !shown.contains("gpt-hidden"),
        "{shown}"
    );
    assert!(!shown.contains('$'), "{shown}");
    let shown = text(&home.run(&["doctor", "--provider", "chatgpt"]));
    assert!(shown.contains("covered by your ChatGPT plan"), "{shown}");
    assert!(!shown.contains("estimated cost"), "{shown}");

    home.works(&["auth", "logout", "chatgpt"]);
    let shown = text(&home.run(&["doctor"]));
    assert!(shown.contains("not signed in to ChatGPT"), "{shown}");
}
