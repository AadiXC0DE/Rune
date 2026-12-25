# rune-agent

Run Rune coding-agent sessions from Python. The package drives a local `rune`
binary through `rune rpc` and needs nothing outside the standard library
(Python 3.9 or later).

Install Rune first and connect a provider once with `rune connect`. The package
finds the binary through the `binary` argument, the `RUNE_BINARY` variable, or
`rune` on `PATH`.
`Rune(args=["--provider", "anthropic@work"])` starts it on another connection, such as one
of several accounts.

```python
from rune_agent import Rune

with Rune() as rune:
    session = rune.session("/work/app")
    result = session.prompt("Why does the build fail? Fix it and run the tests.")
    print(result.stop_reason, result.text)
```

## Tools written in Python

A function becomes a tool the model can call. Its signature becomes the
argument schema, and the first paragraph of its docstring the description.

```python
from rune_agent import Rune, tool

@tool(read_only=True)
def lookup_ticket(id: str) -> str:
    """Look a ticket up in the tracker."""
    return tracker.get(id).summary

with Rune() as rune:
    session = rune.session("/work/app", tools=[lookup_ticket])
    session.prompt("Fix the bug described in ticket T-7.")
```

The handler runs in this process when the model calls the tool. What it returns
is the result; an exception it raises becomes a failed call with the exception's
message. `read_only=True` lets the tool run in plan mode and beside other reads;
`requires_approval=True` sends each call through the approval callback first.
A handler that works long takes `cancel_event()` when it starts and returns once that is
set, which happens when the user stops the turn.

## Streaming, steering, approvals

```python
for event in session.stream("Refactor the parser"):
    if getattr(event, "kind", None) == "text":
        print(event.text, end="", flush=True)

session.steer("Keep the public API unchanged.")   # while a turn runs
session.cancel()                                   # stops the running turn
session.state()     # model, mode, running, messages, usage
session.fork()      # a new session from a copy of the conversation
session.set_mode("plan")
```

`stream` yields `Event` objects (`text`, `thought`, `tool_call`, `tool_update`, `plan`,
`usage`, `mode`, and `notice` for what Rune itself has to say) and ends with the
`TurnResult`, which also has the tokens of the turn (`usage`) and whether what it changed
was checked (`verification`). A notice that came while no turn ran, such as one about the
opening of the session, is the first event of the next turn. Leaving the loop before that, with `break` or an exception, stops the turn
and waits the moment that takes, so the next prompt gets its own answer. An iterator
kept in a variable is still open after `break`: close it with `.close()`, or send the
next prompt from the same thread, which stops it too. A call that needs approval goes to
`approve`; without one it is refused. The permission rules decide which calls those are,
as in a terminal session, so a read inside the workspace runs without asking:

```python
def approve(request):
    return request.tool == "web_fetch"   # True, "always" or False

session = rune.session("/work/app", approve=approve)
```

## Tests

```sh
cargo build -p rune
python -m unittest discover -s bindings/python/tests -p 'test_*.py'
```

The tests run the binary in `target/debug` (or `RUNE_BINARY`) against a scripted
endpoint served by the test itself.
