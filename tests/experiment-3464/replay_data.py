"""Read the synthetic replay's wire payloads and persisted results."""
from pathlib import Path
import sys
from typing import NotRequired, TypedDict

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from script_intake import (JsonObject, JsonValue, expect_object, field_names, optional_value,
                           parse_json, require_int, require_list, require_object, require_str)

Payload = dict[str, object]
Event = tuple[str, Payload]
Effects = dict[str, dict[str, int]]


class World(TypedDict):
    guild: Payload
    members: list[Payload]
    bot_user: Payload
    now: int
    fresh_id: int
    messages: list[tuple[str, Payload]]
    application: Payload
    gateway_url: NotRequired[str]


def contents(value: JsonValue) -> object:
    """Copy arbitrary nested fields for the REST echo and the database row comparison."""
    if isinstance(value, JsonObject):
        return fields(value)
    if isinstance(value, list):
        return [contents(item) for item in value]
    return value


def fields(obj: JsonObject) -> Payload:
    return {key: contents(optional_value(obj, key)) for key in field_names(obj)}


def read_spec(path: Path) -> dict[str, str]:
    obj = expect_object(parse_json(path.read_text()))
    return {k: require_str(obj, k) for k in ("work", "sockets", "database", "delivery", "bot", "result")}


class Run(TypedDict):
    delivery: str
    round: int
    effects: NotRequired[Effects]
    exits: NotRequired[list[str]]
    error: NotRequired[str]


def read_run(obj: JsonObject) -> Run:
    run = Run(delivery=require_str(obj, "delivery"), round=require_int(obj, "round"))
    if optional_value(obj, "error") is not None:
        run["error"] = require_str(obj, "error")
        return run
    effects = require_object(obj, "effects")
    counts: Effects = {}
    for case in field_names(effects):
        rows = require_object(effects, case)
        counts[case] = {key: require_int(rows, key) for key in field_names(rows)}
    run["effects"] = counts
    exits = optional_value(obj, "exits")
    if isinstance(exits, list):
        run["exits"] = [str(item) for item in exits]
    return run


class Results(TypedDict):
    label: str
    runs: list[Run]


def results(raw: str) -> Results:
    data = expect_object(parse_json(raw))
    return Results(label=require_str(data, "label"),
                   runs=[read_run(expect_object(item)) for item in require_list(data, "runs")])
