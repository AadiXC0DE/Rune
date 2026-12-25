"""Tools a Python program gives a Rune session, defined from plain functions."""

from __future__ import annotations

import inspect
import re
import threading
import typing
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, List, Optional

_NAME = re.compile(r"^[A-Za-z0-9_-]{1,64}$")

#: What the thread of a tool call knows of that call.
_CALL = threading.local()


def cancel_event() -> threading.Event:
    """An event that is set when the turn that called the running tool is stopped.

    A tool that works long asks for it when it starts, looks at ``is_set()`` now and
    then, or waits with ``wait(seconds)`` in place of a sleep, and returns once it is
    set. Nobody waits for its result then. Outside a tool the event is never set.
    """
    return getattr(_CALL, "event", None) or threading.Event()


_SCALARS = {
    str: "string",
    int: "integer",
    float: "number",
    bool: "boolean",
}


@dataclass
class Tool:
    """A tool the model may call, run by this program.

    ``handler`` receives the call's arguments as keyword arguments and returns
    the result: a string, or any value, which is turned into text. An exception
    it raises becomes a failed call whose text is the exception's message.
    """

    name: str
    description: str
    handler: Callable[..., Any]
    input_schema: Dict[str, Any] = field(
        default_factory=lambda: {"type": "object", "properties": {}}
    )
    read_only: bool = False
    requires_approval: bool = False

    def __post_init__(self) -> None:
        if not _NAME.match(self.name):
            raise ValueError(
                f"tool name {self.name!r} must be 1 to 64 letters, digits, _ or -"
            )
        if not self.description.strip():
            raise ValueError(f"tool {self.name!r} needs a description")

    def declaration(self) -> Dict[str, Any]:
        """The entry sent under ``_meta.rune.tools``."""
        return {
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "readOnly": self.read_only,
            "requiresApproval": self.requires_approval,
        }

    def run(self, arguments: Dict[str, Any]) -> Dict[str, Any]:
        """Runs the handler and returns the answer to ``_rune/tool/call``."""
        try:
            value = self.handler(**arguments)
        except SystemExit as error:
            # What `argparse` and `click` do on a wrong argument. It ends the thread
            # the handler runs in and nothing else, so nobody would answer the call.
            return _failure(f"the tool tried to end the program, with exit status {error.code}")
        except BaseException as error:  # noqa: BLE001 - every failure is reported to the model
            return _failure(str(error) or type(error).__name__)
        text = value if isinstance(value, str) else _to_text(value)
        return {"content": [{"type": "text", "text": text}], "isError": False}


def tool(
    function: Optional[Callable[..., Any]] = None,
    *,
    name: Optional[str] = None,
    description: Optional[str] = None,
    read_only: bool = False,
    requires_approval: bool = False,
) -> Any:
    """Makes a ``Tool`` from a function, reading its schema from the signature.

    Parameters annotated ``str``, ``int``, ``float``, ``bool``, ``list[...]``,
    ``dict`` or ``Optional[...]`` become JSON schema types; a parameter with a
    default, or an ``Optional`` one, is not required. The description is the
    first paragraph of the docstring unless one is given.

    Use it bare, ``@tool``, or with options, ``@tool(read_only=True)``.
    """

    def build(target: Callable[..., Any]) -> Tool:
        text = description or _first_paragraph(inspect.getdoc(target) or "")
        return Tool(
            name=name or target.__name__,
            description=text,
            handler=target,
            input_schema=schema_of(target),
            read_only=read_only,
            requires_approval=requires_approval,
        )

    if function is not None:
        return build(function)
    return build


def schema_of(function: Callable[..., Any]) -> Dict[str, Any]:
    """The JSON schema of a function's keyword arguments."""
    signature = inspect.signature(function)
    try:
        hints = typing.get_type_hints(function)
    except Exception:  # noqa: BLE001 - unresolvable hints fall back to untyped
        hints = {}
    properties: Dict[str, Any] = {}
    required: List[str] = []
    for parameter in signature.parameters.values():
        if parameter.kind in (parameter.VAR_POSITIONAL, parameter.VAR_KEYWORD):
            continue
        annotation = hints.get(parameter.name, parameter.annotation)
        schema, optional = _schema_for(annotation)
        properties[parameter.name] = schema
        if parameter.default is inspect.Parameter.empty and not optional:
            required.append(parameter.name)
    result: Dict[str, Any] = {"type": "object", "properties": properties}
    if required:
        result["required"] = required
    return result


def _schema_for(annotation: Any) -> "tuple[Dict[str, Any], bool]":
    if annotation is inspect.Parameter.empty or annotation is Any:
        return {}, False
    origin = typing.get_origin(annotation)
    arguments = typing.get_args(annotation)
    if origin is typing.Union:
        rest = [argument for argument in arguments if argument is not type(None)]
        optional = len(rest) != len(arguments)
        if len(rest) == 1:
            schema, _ = _schema_for(rest[0])
            return schema, optional
        return {}, optional
    if annotation in _SCALARS:
        return {"type": _SCALARS[annotation]}, False
    if annotation in (list, List) or origin in (list, List):
        items = _schema_for(arguments[0])[0] if arguments else {}
        return ({"type": "array", "items": items} if items else {"type": "array"}), False
    if annotation in (dict, Dict) or origin in (dict, Dict):
        return {"type": "object"}, False
    return {}, False


def _failure(text: str) -> Dict[str, Any]:
    return {"content": [{"type": "text", "text": text}], "isError": True}


def _first_paragraph(text: str) -> str:
    return text.strip().split("\n\n", 1)[0].replace("\n", " ").strip()


def _to_text(value: Any) -> str:
    import json

    try:
        return json.dumps(value, ensure_ascii=False)
    except (TypeError, ValueError):
        return str(value)
