"""Drives Rune sessions over `rune rpc`: newline-delimited JSON-RPC on stdio."""

from __future__ import annotations

import itertools
import json
import os
import queue
import shutil
import subprocess
import threading
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from typing import Any, Callable, Deque, Dict, Iterable, Iterator, List, Optional, Sequence, Union

from ._tools import _CALL, Tool, _failure

PROTOCOL_VERSION = 1

#: The largest message Rune reads, in bytes.
_MAX_MESSAGE = 8 * 1024 * 1024

#: How many notices are kept for the next turn of a session; the oldest go first.
_KEPT_NOTICES = 64

#: The code of an error that says the program has ended.
_ENDED = -32000

#: What an approval callback may answer: ``True`` or ``"once"`` allows this
#: call, ``"always"`` allows it for the rest of the session, ``False`` or
#: ``"reject"`` refuses it.
Approval = Union[bool, str]


class RuneError(Exception):
    """A failure reported by Rune or by the connection to it."""

    def __init__(self, message: str, code: Optional[int] = None, data: Any = None):
        super().__init__(message)
        self.code = code
        self.data = data


@dataclass
class Event:
    """One thing that happened during a turn.

    ``kind`` is ``text``, ``thought``, ``tool_call``, ``tool_update``, ``plan``,
    ``usage``, ``mode``, ``notice`` or ``other``; ``data`` is the update as Rune sent it.
    A ``notice`` is what Rune itself has to say, such as that it tries again.
    """

    kind: str
    data: Dict[str, Any]

    @property
    def text(self) -> str:
        """The text of a ``text``, ``thought`` or ``notice`` event, else an empty string."""
        if self.kind == "notice":
            said = (self.data.get("title"), self.data.get("description"))
            return "\n".join(str(part) for part in said if part)
        content = self.data.get("content")
        if isinstance(content, dict) and content.get("type") == "text":
            return str(content.get("text", ""))
        return ""


@dataclass
class PermissionRequest:
    """A call the model wants to make that needs this program's approval."""

    session_id: str
    tool: str
    title: str
    arguments: Dict[str, Any]


@dataclass
class TurnResult:
    """How a prompt ended, with what the model said and did."""

    stop_reason: str
    text: str
    events: List[Event] = field(default_factory=list)
    #: The tokens of the turn, those of children and helpers included: ``inputTokens``,
    #: ``outputTokens``, ``totalTokens`` and, where the provider says them,
    #: ``cachedReadTokens``, ``cachedWriteTokens`` and ``thoughtTokens``. ``None`` when
    #: it counts none.
    usage: Optional[Dict[str, int]] = None
    #: For a turn that changed files, whether a check passed after the last change, and
    #: what is known of that. ``None`` for any other.
    verification: Optional[str] = None
    verification_facts: Optional[Dict[str, Any]] = None

    @property
    def tool_calls(self) -> List[Dict[str, Any]]:
        """Every tool call the turn announced, as Rune reported it."""
        return [event.data for event in self.events if event.kind == "tool_call"]


_KINDS = {
    "agent_message_chunk": "text",
    "agent_thought_chunk": "thought",
    "tool_call": "tool_call",
    "tool_call_update": "tool_update",
    "plan": "plan",
    "usage_update": "usage",
    "current_mode_update": "mode",
    "notice": "notice",
}


def find_binary(binary: Optional[str] = None) -> str:
    """Returns the Rune program to run: ``binary``, ``RUNE_BINARY``, or ``rune`` on PATH."""
    candidate = binary or os.environ.get("RUNE_BINARY") or shutil.which("rune")
    if not candidate:
        raise RuneError(
            "rune was not found: install it, put it on PATH, or set RUNE_BINARY"
        )
    return candidate


class Rune:
    """One `rune rpc` process, which can hold several sessions.

    Use it as a context manager, or call ``close`` when done::

        with Rune() as rune:
            session = rune.session(cwd="/work/app")
            print(session.prompt("What does this project do?").text)
    """

    def __init__(
        self,
        binary: Optional[str] = None,
        *,
        args: Sequence[str] = (),
        env: Optional[Dict[str, str]] = None,
        cwd: Optional[str] = None,
        timeout: float = 30.0,
    ):
        self._timeout = timeout
        self._ids = itertools.count(1)
        self._lock = threading.Lock()
        self._write_lock = threading.Lock()
        self._pending: Dict[int, "queue.Queue[Dict[str, Any]]"] = {}
        self._sessions: Dict[str, "Session"] = {}
        # Notices about a session that came before the answer that names it.
        self._early: Dict[str, Deque[Event]] = {}
        # What Rune asked of this program and waits for, by the id of the request.
        self._asked: Dict[Any, threading.Event] = {}
        self._workers = ThreadPoolExecutor(max_workers=8, thread_name_prefix="rune-tool")
        self._stderr: List[str] = []
        self._closed = False
        # What the program said when it ended.
        self._ended: Optional[str] = None
        program = find_binary(binary)
        if cwd is not None and not os.path.isdir(cwd):
            raise RuneError(f"rune cannot start in {cwd}: there is no such folder")
        try:
            self._process = subprocess.Popen(
                [program, *args, "rpc"],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                cwd=cwd,
                env=env,
                text=True,
                encoding="utf-8",
                bufsize=1,
            )
        except OSError as error:
            raise RuneError(f"{program} could not be started: {error.strerror or error}") from error
        self._errors = threading.Thread(target=self._drain_stderr, name="rune-stderr", daemon=True)
        self._errors.start()
        self._reader = threading.Thread(target=self._read, name="rune-read", daemon=True)
        self._reader.start()
        try:
            self.info = self.request(
                "initialize",
                {
                    "protocolVersion": PROTOCOL_VERSION,
                    "clientCapabilities": {"session": {"notices": {}}},
                    "clientInfo": {"name": "rune-agent-python", "version": _version()},
                },
            )
        except BaseException:
            self.close()
            raise

    def __enter__(self) -> "Rune":
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()

    def session(
        self,
        cwd: Optional[str] = None,
        *,
        tools: Iterable[Tool] = (),
        approve: Optional[Callable[[PermissionRequest], Approval]] = None,
        mcp_servers: Sequence[Dict[str, Any]] = (),
    ) -> "Session":
        """Opens a session in ``cwd`` (default: the directory Rune started in).

        ``tools`` are offered to the model and run here. ``approve`` answers each
        call that needs approval; without it every such call is refused.
        """
        tools = list(tools)
        params: Dict[str, Any] = {"mcpServers": list(mcp_servers)}
        if cwd is not None:
            params["cwd"] = os.path.abspath(cwd)
        if tools:
            params["_meta"] = {"rune": {"tools": [tool.declaration() for tool in tools]}}
        result = self.request("session/new", params)
        return self._add(Session(self, result["sessionId"], tools, approve))

    def request(self, method: str, params: Dict[str, Any], timeout: Optional[float] = None) -> Any:
        """Sends a request and waits for its result, raising ``RuneError`` on an error."""
        replies = self._send_request(method, params)
        try:
            reply = replies.get(timeout=self._timeout if timeout is None else timeout)
        except queue.Empty:
            raise RuneError(f"rune did not answer {method} in time") from None
        return _result_of(reply)

    def close(self) -> None:
        """Ends the process and every session it holds."""
        if self._closed:
            return
        self._closed = True
        try:
            if self._process.stdin:
                self._process.stdin.close()
        except OSError:
            pass
        try:
            self._process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self._process.kill()
            self._process.wait()
        # The readers end at the pipes' end of file; their streams close after.
        self._reader.join(timeout=5)
        for stream in (self._process.stdout, self._process.stderr):
            try:
                if stream is not None:
                    stream.close()
            except OSError:
                pass
        self._workers.shutdown(wait=False)

    @property
    def stderr(self) -> str:
        """What Rune wrote to its standard error so far."""
        return "".join(self._stderr)

    # Internals.

    def _add(self, session: "Session") -> "Session":
        """Takes in a session that was just opened, with what was said of it before."""
        with self._lock:
            session._unheard.extend(self._early.pop(session.id, ()))
            self._sessions[session.id] = session
        return session

    def _send_request(self, method: str, params: Dict[str, Any]) -> "queue.Queue[Dict[str, Any]]":
        if self._closed:
            raise RuneError("this Rune process is closed")
        identifier = next(self._ids)
        replies: "queue.Queue[Dict[str, Any]]" = queue.Queue()
        line = _encoded({"jsonrpc": "2.0", "id": identifier, "method": method, "params": params})
        with self._lock:
            if self._ended is not None:
                raise RuneError(self._ended, _ENDED)
            self._pending[identifier] = replies
        try:
            self._write(line)
        except RuneError:
            with self._lock:
                self._pending.pop(identifier, None)
            raise
        return replies

    def _notify(self, method: str, params: Dict[str, Any]) -> None:
        self._write(_encoded({"jsonrpc": "2.0", "method": method, "params": params}))

    def _write(self, line: str) -> None:
        with self._write_lock:
            stdin = self._process.stdin
            if stdin is None:
                raise RuneError("rune's input is closed")
            try:
                stdin.write(line + "\n")
                stdin.flush()
            except (BrokenPipeError, OSError, ValueError) as error:
                raise RuneError(f"rune is not running: {self.stderr.strip() or error}") from error

    def _read(self) -> None:
        stdout = self._process.stdout
        assert stdout is not None
        for line in stdout:
            line = line.strip()
            if not line:
                continue
            try:
                frame = json.loads(line)
            except ValueError:
                continue
            self._dispatch(frame)
        # The process ended: every waiter gets an error instead of hanging.
        said = self._last_words()
        ended = {"error": {"code": _ENDED, "message": said}}
        with self._lock:
            self._ended = said
            waiting = list(self._pending.values())
            self._pending.clear()
            sessions = list(self._sessions.values())
        for replies in waiting:
            replies.put(ended)
        for session in sessions:
            session._events.put(("ended", ended))

    def _last_words(self) -> str:
        """How the program ended, with what it wrote to its standard error."""
        try:
            status: Optional[int] = self._process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            status = None
        self._errors.join(timeout=5)
        said = "rune exited" + ("" if status is None else f" with status {status}")
        written = self.stderr.strip()
        return f"{said}: {written}" if written else said

    def _dispatch(self, frame: Dict[str, Any]) -> None:
        method = frame.get("method")
        if method is None:
            identifier = frame.get("id")
            with self._lock:
                replies = self._pending.pop(identifier, None) if isinstance(identifier, int) else None
            if replies is not None:
                replies.put(frame)
            return
        params = frame.get("params") or {}
        if "id" in frame:
            cancelled = threading.Event()
            with self._lock:
                self._asked[frame["id"]] = cancelled
            self._workers.submit(self._answer, frame["id"], method, params, cancelled)
            return
        if method == "$/cancel_request":
            with self._lock:
                withdrawn = self._asked.get(params.get("requestId"))
            if withdrawn is not None:
                withdrawn.set()
            return
        if method == "session/update":
            identifier = params.get("sessionId")
            if not isinstance(identifier, str):
                return
            update = params.get("update") or {}
            event = Event(_KINDS.get(update.get("sessionUpdate", ""), "other"), update)
            with self._lock:
                session = self._sessions.get(identifier)
                if session is None and event.kind == "notice":
                    self._early.setdefault(identifier, deque(maxlen=_KEPT_NOTICES)).append(event)
            if session is not None:
                session._hear(event)

    def _answer(
        self, identifier: Any, method: str, params: Dict[str, Any], cancelled: threading.Event
    ) -> None:
        _CALL.event = cancelled
        try:
            result = self._handle(method, params)
            line = _encoded({"jsonrpc": "2.0", "id": identifier, "result": result})
        except _TooLarge as error:
            failure = _failure(f"the tool returned too much: {error}; ask it for less")
            line = _encoded({"jsonrpc": "2.0", "id": identifier, "result": failure})
        except BaseException as error:  # noqa: BLE001 - the server is always answered
            said = {"code": -32603, "message": str(error) or type(error).__name__}
            line = _encoded({"jsonrpc": "2.0", "id": identifier, "error": said})
        finally:
            _CALL.event = None
            with self._lock:
                self._asked.pop(identifier, None)
        try:
            self._write(line)
        except RuneError:
            pass

    def _handle(self, method: str, params: Dict[str, Any]) -> Any:
        session = self._session(params.get("sessionId"))
        if method == "_rune/tool/call":
            if session is None:
                raise RuneError("the call names no session this program opened")
            return session._run_tool(params.get("name", ""), params.get("arguments") or {})
        if method == "session/request_permission":
            if session is None:
                return {"outcome": {"outcome": "selected", "optionId": "reject_once"}}
            return session._permission(params)
        raise RuneError(f"this program does not handle {method}")

    def _session(self, identifier: Any) -> Optional["Session"]:
        with self._lock:
            return self._sessions.get(identifier) if isinstance(identifier, str) else None

    def _drain_stderr(self) -> None:
        stderr = self._process.stderr
        assert stderr is not None
        for line in stderr:
            self._stderr.append(line)


class _Turn:
    """One prompt of a session, with a queue of its own. The session is held until it ends."""

    def __init__(self, session: "Session"):
        self.events: "queue.Queue[Any]" = queue.Queue()
        self.thread = threading.get_ident()
        self._session = session
        self._sent = False
        self._ended = False
        self._answered = threading.Event()
        #: Whether the program took all the turn had to say, up to its result.
        self.heard = False
        with session._hearing:
            while session._unheard:
                self.events.put(("event", session._unheard.popleft()))
            session._events = self.events
            session._running = self

    def send(self, text: str) -> None:
        replies = self._session._rune._send_request(
            "session/prompt",
            {"sessionId": self._session.id, "prompt": [{"type": "text", "text": text}]},
        )
        self._sent = True

        def forward() -> None:
            reply = replies.get()
            self._answered.set()
            self.events.put(("done", reply))

        threading.Thread(target=forward, name="rune-prompt", daemon=True).start()

    def end(self) -> None:
        """Lets the session go, after stopping a turn that has not been answered."""
        if self._ended:
            return
        self._ended = True
        try:
            if self._sent and not self._answered.is_set():
                try:
                    self._session.cancel()
                except RuneError:
                    pass  # The process ended, which answers the prompt too.
                self._answered.wait()
        finally:
            session = self._session
            with session._hearing:
                session._running = None
                # What came behind the result is for the next turn. The rest of a turn
                # that was left is of no use to it.
                while self.heard and not self.events.empty():
                    kind, payload = self.events.get_nowait()
                    if kind == "event" and payload.kind == "notice":
                        session._unheard.append(payload)
            session._turn.release()


class Session:
    """A conversation in one workspace. Made by ``Rune.session``."""

    def __init__(
        self,
        rune: Rune,
        identifier: str,
        tools: List[Tool],
        approve: Optional[Callable[[PermissionRequest], Approval]],
    ):
        self._rune = rune
        self.id = identifier
        self._tools = {tool.name: tool for tool in tools}
        self._approve = approve
        self._events: "queue.Queue[Any]" = queue.Queue()
        self._turn = threading.Lock()
        self._running: Optional[_Turn] = None
        # Held where a turn begins or ends, so that no notice falls between two.
        self._hearing = threading.Lock()
        # Notices that came while no turn ran.
        self._unheard: Deque[Event] = deque(maxlen=_KEPT_NOTICES)

    def _hear(self, event: Event) -> None:
        """Hands an event to the running turn, or keeps a notice for the next one."""
        with self._hearing:
            if self._running is not None:
                self._events.put(("event", event))
            elif event.kind == "notice":
                self._unheard.append(event)

    def prompt(self, text: str, on_event: Optional[Callable[[Event], None]] = None) -> TurnResult:
        """Sends a prompt and waits for the turn to end, returning its result."""
        events: List[Event] = []
        result: Optional[TurnResult] = None
        for event in self.stream(text):
            if isinstance(event, TurnResult):
                result = event
                break
            events.append(event)
            if on_event is not None:
                on_event(event)
        assert result is not None
        return result

    def stream(self, text: str) -> Iterator[Union[Event, TurnResult]]:
        """Sends a prompt and yields each ``Event`` as it happens, then the ``TurnResult``.

        Leaving the loop before the result stops the turn, and so does another prompt
        from the thread that left it. A ``notice`` that came while no turn ran, such as
        one about the opening of the session, is the first thing the next turn yields.
        """
        left = self._running
        if left is not None and left.thread == threading.get_ident():
            # Kept in a variable, so nothing closed it, and waiting for it would never end.
            left.end()
        self._turn.acquire()
        turn = _Turn(self)
        try:
            turn.send(text)
            collected: List[Event] = []
            while True:
                kind, payload = turn.events.get()
                if kind == "event":
                    collected.append(payload)
                    yield payload
                    continue
                if kind == "failed":
                    raise payload
                reply = payload
                turn.heard = True
                break
            outcome = _result_of(reply)
            text_parts = [event.text for event in collected if event.kind == "text"]
            proof = (outcome.get("_meta") or {}).get("rune") or {}
            yield TurnResult(
                stop_reason=str(outcome.get("stopReason", "")),
                text="".join(text_parts),
                events=collected,
                usage=outcome.get("usage"),
                verification=proof.get("verification"),
                verification_facts=proof.get("verification_facts"),
            )
        finally:
            turn.end()

    def steer(self, text: str) -> None:
        """Hands text to the running turn at its next step; raises if none is running."""
        self._rune.request("_rune/session/steer", {"sessionId": self.id, "text": text})

    def cancel(self) -> None:
        """Stops the running turn; its ``prompt`` returns with ``stop_reason`` ``cancelled``."""
        self._rune._notify("session/cancel", {"sessionId": self.id})

    def state(self) -> Dict[str, Any]:
        """The model, mode, message count, token use and whether a turn runs."""
        return self._rune.request("_rune/session/state", {"sessionId": self.id})

    def fork(self) -> "Session":
        """A new session that starts from a copy of this conversation."""
        result = self._rune.request("_rune/session/fork", {"sessionId": self.id})
        tools = list(self._tools.values())
        return self._rune._add(Session(self._rune, result["sessionId"], tools, self._approve))

    def set_mode(self, mode: str) -> None:
        """Switches the permission mode: ``ask``, ``auto``, ``full_access`` or ``plan``."""
        self._rune.request("session/set_mode", {"sessionId": self.id, "modeId": mode})

    def close(self) -> None:
        """Closes the session; its saved record stays."""
        self._rune.request("session/close", {"sessionId": self.id})
        with self._rune._lock:
            self._rune._sessions.pop(self.id, None)

    def _run_tool(self, name: str, arguments: Dict[str, Any]) -> Dict[str, Any]:
        tool = self._tools.get(name)
        if tool is None:
            return {"content": [{"type": "text", "text": f"no tool named {name}"}], "isError": True}
        return tool.run(arguments)

    def _permission(self, params: Dict[str, Any]) -> Dict[str, Any]:
        call = params.get("toolCall") or {}
        request = PermissionRequest(
            session_id=self.id,
            tool=str(call.get("name", "")),
            title=str(call.get("title", "")),
            arguments=call.get("rawInput") or {},
        )
        try:
            answer: Approval = False if self._approve is None else self._approve(request)
        except BaseException as error:  # noqa: BLE001 - raised where the prompt was sent
            self._events.put(("failed", error))
            return {"outcome": {"outcome": "cancelled"}}
        option = {
            True: "allow_once",
            "once": "allow_once",
            "always": "allow_always",
            False: "reject_once",
            "reject": "reject_once",
        }.get(answer, "reject_once")
        return {"outcome": {"outcome": "selected", "optionId": option}}


class _TooLarge(RuneError):
    """A message Rune would not read."""


def _encoded(frame: Dict[str, Any]) -> str:
    """The line a message is sent as. One that Rune would not read is refused here."""
    line = json.dumps(frame, ensure_ascii=False, separators=(",", ":"))
    try:
        size = len(line.encode("utf-8"))
    except UnicodeEncodeError:
        # Half a character, such as a file name read with `surrogateescape` has. It
        # can be written as an escape, which Rune reads as the replacement character.
        line = json.dumps(frame, separators=(",", ":"))
        size = len(line)
    if size > _MAX_MESSAGE:
        raise _TooLarge(f"the message holds {size} bytes, and Rune takes at most {_MAX_MESSAGE}")
    return line


def _result_of(reply: Dict[str, Any]) -> Any:
    error = reply.get("error")
    if error:
        raise RuneError(str(error.get("message", "rune reported an error")), error.get("code"), error.get("data"))
    return reply.get("result")


def _version() -> str:
    from . import __version__

    return __version__
