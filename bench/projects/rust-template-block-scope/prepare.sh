# The packages of Cargo.lock, each checked by cargo against its hash there.
CARGO_NET_OFFLINE=false cargo vendor --locked "$DEPS/vendor" > /dev/null
rm -rf "$HOME/.cargo"
mkdir "$HOME/.cargo"
cat > "$HOME/.cargo/config.toml" <<END
[source.crates-io]
replace-with = "vendored"

[source.vendored]
directory = "$DEPS/vendor"
END
# Built once, so that a run does not begin with it.
cargo test --locked --no-run -p minijinja --features=json,urlencode,internal_debug,loop_controls --lib --tests
