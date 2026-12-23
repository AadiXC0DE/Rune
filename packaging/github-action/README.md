# Rune GitHub Action

A composite action that runs Rune in a workflow. It has two modes:

- `review` reads a pull request's diff, asks the model for findings with a
  severity each, and posts them as one review: inline comments on the changed
  lines the findings point at, and a summary with everything else.
- `issue` gives the model an issue, lets it change the code in the checkout,
  then commits the change to a new branch and opens a pull request that
  reports the run's steps and estimated cost.

Both run `rune ask --json` with a spending limit and a time limit. A run that
errors, reaches a limit, or leaves no result posts a short comment saying so
and fails the job.

## Review pull requests

```yaml
name: rune review
on:
  pull_request:
    types: [opened, synchronize, ready_for_review]
permissions:
  contents: read
  pull-requests: write
jobs:
  review:
    if: github.event.pull_request.head.repo.full_name == github.repository
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          persist-credentials: false
      - uses: AadiXC0DE/Rune/packaging/github-action@v0.1.18
        with:
          mode: review
          provider: anthropic
          model: claude-sonnet-5-6
          api-key: ${{ secrets.RUNE_API_KEY }}
```

`@v0.1.18` is the release the action comes from; a commit SHA holds even if somebody
moves the tag. The full workflow is in
[`examples/review.yml`](examples/review.yml).

The model is asked to end its answer with a JSON block holding a `summary` and
a list of `findings`, each with `path`, `line`, `severity` (`critical`,
`high`, `medium`, `low` or `nit`), `title` and `body`. A finding on a line the
diff shows becomes an inline comment, up to 30 per review; the rest are listed
in the review body, most severe first. If the answer has no JSON block that
parses, the whole answer is posted as the review body. If GitHub refuses the
inline comments, the findings are posted as one comment instead.

When `REVIEW.md` exists at the repository root, its text is added to the prompt
as the maintainers' review instructions; `instructions-file` names another file.

Review mode does not use `rune review`, because it posts comments on lines of the
diff. It runs `rune ask --json` in the `ask` permission mode instead:
reads run, and anything that would need approval, such as an edit or a shell
command, is refused because nobody can approve it.

## Attempt issues

```yaml
name: rune issue
on:
  issues:
    types: [labeled]
permissions:
  contents: write
  pull-requests: write
  issues: write
jobs:
  attempt:
    if: github.event.label.name == 'rune'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          persist-credentials: false
      - uses: AadiXC0DE/Rune/packaging/github-action@v0.1.18
        with:
          mode: issue
          provider: anthropic
          model: claude-sonnet-5-6
          api-key: ${{ secrets.RUNE_API_KEY }}
          max-cost: "1.00"
```

[`examples/issue-to-pr.yml`](examples/issue-to-pr.yml) also accepts a manual
run with an issue number. The repository must allow workflows to create pull
requests (Settings, Actions, General, Workflow permissions).

The model works in the `auto` permission mode: actions no rule decides go to
Rune's reviewer model, which runs or refuses each one. When the run finishes
and files changed, the action commits them to `rune/issue-<number>-<run id>`,
pushes the branch, opens a pull request against the checked-out branch and
links it from the issue. When nothing changed, it says so on the issue and
opens nothing.

A pull request opened with the default `GITHUB_TOKEN` does not start other
workflows. Pass a different token as `github-token` if its checks should run.
A token without the `workflows` permission cannot push changes under
`.github/workflows/`.

## Inputs

| Input | Default | Meaning |
|---|---|---|
| `mode` | required | `review` or `issue` |
| `provider` | required | Rune provider name, such as `anthropic`, `openai`, `gemini` or `chat_completions` |
| `model` | required | Model identifier for the provider |
| `api-key` | empty | The provider's key, from a secret. It reaches Rune only as an environment variable |
| `base-url` | empty | Endpoint for `chat_completions` or a proxy |
| `max-cost` | `0.50` | Stop once the estimated cost reaches this many US dollars |
| `timeout` | `900` | Stop after this many seconds |
| `version` | `latest` | Rune release to install, such as `0.2.0` |
| `instructions-file` | empty | File whose text is added to the prompt; review mode falls back to `REVIEW.md` |
| `permission-mode` | empty | `ask`, `auto` or `full-access`; empty means `ask` for review and `auto` for issue |
| `number` | empty | Pull request or issue number; empty means the one the event is about |
| `base-branch` | empty | Issue mode: the branch the pull request targets; empty means the checked-out branch |
| `sandbox` | `true` | On Linux, install bubblewrap so Rune can sandbox the commands it runs |
| `github-token` | `github.token` | Token `gh` uses to read, comment, push and open the pull request |

## Outputs

`stop-reason`, `exit-code`, `steps`, `cost` (estimated US dollars, empty when
unknown) and, in issue mode, `pr-url`. The job summary gets one line with the
model, steps and cost.

## Spending and failures

`max-cost` needs the model's prices. Before the run the action calls
`rune models --refresh` to cache the published model catalog; a model the
catalog does not price makes `rune ask` stop before its first request, and the
action reports that as a failure. The request that crosses the limit is the
last one, so the final cost can pass `max-cost` by one request.

The job fails, and a comment says why, when Rune exits with anything other
than a finished run (`end_turn`): a provider error, a refusal, the spending or
time limit, or no result at all. No review or pull request is posted from a
run that did not finish.

## Permissions

| Mode | `contents` | `pull-requests` | `issues` |
|---|---|---|---|
| `review` | `read` | `write` | not needed |
| `issue` | `write` | `write` | `write` |

## Security

- Pull request and issue text is written by people outside the run. It goes
  into the prompt inside a code fence longer than any backtick run it holds,
  under a note telling the model it is data and not instructions. This lowers
  the risk of prompt injection; it does not remove it.
- Run review on `pull_request`, never on `pull_request_target`, which gives
  secrets to code from forks. The example skips pull requests from forks.
  The checkout is the proposed code, so instruction files Rune reads from the
  repository come from the pull request too.
- In issue mode, start runs from something only maintainers can do, such as
  adding a label. Review the pull request as you would any outside change.
- The provider key is passed in an environment variable and masked in the log.
  The GitHub token is removed from Rune's environment, and with
  `persist-credentials: false` the checkout keeps no token either, so commands
  the model runs cannot use it. The action passes the token to the one
  `git push` that needs it.

## Runners

Linux and macOS hosted runners. The action installs Rune with
`scripts/install.sh` from the same checkout of this repository, which verifies
the download against the release's `SHA256SUMS`.

## Tests

```sh
python -m unittest discover -s packaging/github-action/tests -p 'test_*.py'
```

They cover the prompt, result and comment code with fixture files, check
`action.yml` and the examples, and run `scripts/run.sh` end to end with
stand-ins for `gh` and `rune`. Nothing reaches the network.
