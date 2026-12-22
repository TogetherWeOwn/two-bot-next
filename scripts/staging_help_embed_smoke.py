#!/usr/bin/env python3
"""Live staging embed smoke: post, read back, assert the brand (stdlib only)."""

import argparse
from dataclasses import dataclass, field
import http.client
import json
import os
from pathlib import Path
import sys
import time
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
import staging_automation_read_smoke as fenced

from script_intake import no_redirect_opener, read_with_overflow

API = fenced.API
SCHEMA = "help_embed_smoke.v3"
USER_AGENT = "two-bot-next-staging-help-embed-smoke/1.0"
BODY_CAP = fenced.BODY_CAP
PAYLOAD_CAP = 1 << 20
TIMEOUT_SECONDS = 15
# Guild text (0) and announcement (5) channels accept bot message posts.
TEXT_CHANNEL_TYPES = (0, 5)
TEXT_ONLY_FOOTER_KEYS = ("rsvp_ok", "rsvp_error", "voice_ok", "voice_warn", "voice_error")
EMBED_KEYS = ("help", "help_topic", "help_warn", "help_error",
              "announcement", "echo", *TEXT_ONLY_FOOTER_KEYS)
PRODUCT_APPLICATION_IDS = (
    fenced.STAGING_APPLICATION_ID,
    "1539711683898118154",
    "1537629682449649724",
)
RECONCILE_PAGE_SIZE = 10
RECONCILE_MAX_PAGES = 10


class Refused(Exception):
    """A fence refused the run before anything was posted (exit 2)."""


class SmokeFail(Exception):
    """One check's fixed failure reason (exit 1 for that row)."""


class UncertainOutcome(SmokeFail):
    """A request whose server-side effect is unknown (transport loss, a
    5xx or an unreadable answer to a POST). A post that fails this way may
    have committed, so the caller must reconcile before any retry."""


@dataclass
class Row:
    name: str
    result: str
    actual: str
    message_id: str | None = None
    duration_ms: int = 0
    cleanup_failed: bool = False

    def line(self):
        return f"{self.result.upper():7} {self.name}: {self.actual}"

    def record(self):
        row = {"name": self.name, "result": self.result,
               "actual": self.actual, "duration_ms": self.duration_ms}
        if self.message_id is not None:
            row["message_id"] = self.message_id
        if self.cleanup_failed:
            row["cleanup_failed"] = True
        return row


@dataclass
class Report:
    rows: list = field(default_factory=list)
    refused: str | None = None

    @property
    def verdict(self):
        if self.refused is not None:
            return "REFUSED"
        return "PASS" if all(row.result == "pass" for row in self.rows) else "FAIL"

    def exit_code(self):
        if any(row.cleanup_failed for row in self.rows):
            return 3
        return {"PASS": 0, "FAIL": 1, "REFUSED": 2}[self.verdict]

    def evidence(self):
        out = {"schema": SCHEMA, "verdict": self.verdict,
               "rows": [row.record() for row in self.rows]}
        if self.refused is not None:
            out["refusal"] = self.refused
        return out


def load_payloads(path):
    try:
        raw = Path(path).read_bytes()
    except OSError:
        raise Refused("refusing: payload file unreadable")
    if len(raw) > PAYLOAD_CAP:
        raise Refused("refusing: payload file over the size cap")
    try:
        payloads = fenced._loads_bounded(
            raw, object_pairs_hook=fenced._reject_duplicate_keys)
    except (ValueError, UnicodeDecodeError, RecursionError):
        raise Refused("refusing: payload file is not valid bounded JSON")
    if not isinstance(payloads, dict) or payloads.get("schema") != SCHEMA:
        raise Refused("refusing: payload schema is not " + SCHEMA)
    expected = payloads.get("expected")
    embeds = payloads.get("embeds")
    if not isinstance(expected, dict) or not isinstance(embeds, dict):
        raise Refused("refusing: payload carries no expectations or embeds")
    if expected.keys() != embeds.keys() or set(embeds) != set(EMBED_KEYS):
        raise Refused("refusing: payload does not match the required embed inventory")
    for key in EMBED_KEYS:
        brand = expected[key]
        if not isinstance(brand, dict) or "icon_url" not in brand:
            raise Refused(f"refusing: payload expectations for {key} are incomplete")
        color, footer_text, icon_url = (brand.get(field) for field in
                                        ("color", "footer_text", "icon_url"))
        if type(color) is not int or not (0 <= color <= 0xFFFFFF):
            raise Refused(f"refusing: payload expected colour for {key} is not a Discord colour")
        if not isinstance(footer_text, str) or not footer_text:
            raise Refused(f"refusing: payload expected footer text for {key} is missing")
        if key in TEXT_ONLY_FOOTER_KEYS:
            if icon_url is not None:
                raise Refused(f"refusing: payload footer for {key} must be text-only")
        elif not isinstance(icon_url, str) or not icon_url.startswith("https://"):
            raise Refused(f"refusing: payload expected icon url for {key} is not https")
        embed = embeds[key]
        if brand_fault(embed, brand) is not None:
            raise Refused(f"refusing: payload embed {key} already misses the brand")
        description = embed.get("description")
        if not isinstance(description, str) or not description:
            raise Refused(f"refusing: payload embed {key} has no description")
    return expected, {key: embeds[key] for key in EMBED_KEYS}


def brand_fault(embed, expected):
    if not isinstance(embed, dict):
        return "embed is not an object"
    color = embed.get("color")
    if type(color) is not int or not 0 <= color <= 0xFFFFFF:
        return "colour is missing or invalid"
    if color != expected["color"]:
        return f"colour is {color}, expected {expected['color']}"
    footer = embed.get("footer")
    if not isinstance(footer, dict):
        return "footer is missing"
    if footer.get("text") != expected["footer_text"]:
        return "footer text does not match"
    if footer.get("icon_url") != expected["icon_url"]:
        return "footer icon url does not match"
    if embed.get("author") is not None:
        return "embed has an unexpected author"
    return None


def make_transport(token):

    def transport(method, path, payload=None):
        data = None
        headers = {"Authorization": "Bot " + token, "User-Agent": USER_AGENT,
                   "Cache-Control": "no-cache"}
        if payload is not None:
            data = json.dumps(payload).encode()
            headers["Content-Type"] = "application/json"
        try:
            request = urllib.request.Request(
                API + path, data=data, method=method, headers=headers)
            with no_redirect_opener(
                redirect_error=lambda: SmokeFail(
                    "authenticated request answered a redirect (not followed)"),
            ).open(
                    request, timeout=TIMEOUT_SECONDS) as response:
                return response.status, read_with_overflow(response, BODY_CAP)
        except urllib.error.HTTPError as error:
            return error.code, read_with_overflow(error, BODY_CAP)
        except ValueError:
            # Header validation/encoding failures name the header value in
            # the exception text; never let that reach a traceback or log.
            raise SmokeFail("credential is malformed; request not sent")

    return transport


def call_json(transport, method, path, payload=None, expect=(200,)):
    try:
        status, body = transport(method, path, payload)
    except (OSError, http.client.HTTPException) as error:
        raise UncertainOutcome(
            f"discord did not respond ({error.__class__.__name__})")
    if status == 401:
        raise SmokeFail("credential refused (401); rotation is an operator decision")
    if status == 403:
        raise SmokeFail("test bot lacks access (403)")
    if status == 429:
        raise SmokeFail("rate limited (429); rerun later")
    if status not in expect:
        # A 5xx to a POST may still have committed the message.
        fail = UncertainOutcome if method == "POST" and status >= 500 else SmokeFail
        raise fail(f"discord answered {status}, expected {'/'.join(map(str, expect))}")
    if not body:
        return None
    fail = UncertainOutcome if method == "POST" else SmokeFail
    if len(body) > BODY_CAP:
        raise fail("discord answered over the body cap")
    try:
        return fenced._loads_bounded(
            body, object_pairs_hook=fenced._reject_duplicate_keys)
    except (ValueError, UnicodeDecodeError, RecursionError):
        raise fail("discord answered with invalid JSON")


def check_identity(transport, guild_id):
    me = call_json(transport, "GET", "/users/@me")
    if not isinstance(me, dict) or not fenced.is_snowflake(me.get("id")):
        raise SmokeFail("token identity read answered without a valid bot id")
    if me.get("bot") is not True:
        raise SmokeFail("token does not belong to a bot account")
    if me["id"] in PRODUCT_APPLICATION_IDS:
        raise SmokeFail("token belongs to a product application, not the test bot")
    guilds = call_json(transport, "GET", "/users/@me/guilds")
    if (not isinstance(guilds, list) or len(guilds) != 1
            or not isinstance(guilds[0], dict)
            or guilds[0].get("id") != guild_id):
        raise SmokeFail("test bot is not a member of exactly the staging guild")
    return me["id"]


def check_channel(transport, channel_id, guild_id):
    channel = call_json(transport, "GET", f"/channels/{channel_id}")
    if not isinstance(channel, dict):
        raise SmokeFail("channel read answered without an object")
    if channel.get("guild_id") != guild_id:
        raise SmokeFail("channel is not in the staging guild")
    kind = channel.get("type")
    if type(kind) is not int or kind not in TEXT_CHANNEL_TYPES:
        raise SmokeFail("channel is not a guild text channel")


def rendered_text(embed):
    def trim(text):
        return text.strip() if isinstance(text, str) else None

    fields = embed.get("fields", [])
    if not isinstance(fields, list) or any(not isinstance(field, dict) for field in fields):
        return None
    return (trim(embed.get("title")), trim(embed.get("description")),
            [(trim(field.get("name")), trim(field.get("value")), field.get("inline", False))
             for field in fields])


def assert_message(message, embed, expected, application_id, channel_id, message_id):
    if not isinstance(message, dict):
        raise SmokeFail("read-back answered without an object")
    if message.get("id") != message_id:
        raise SmokeFail("read-back id disagrees with the posted message")
    if message.get("channel_id") != channel_id:
        raise SmokeFail("read-back is in a different channel")
    author = message.get("author")
    if not isinstance(author, dict) or author.get("id") != application_id:
        raise SmokeFail("read-back author is not the test bot")
    embeds = message.get("embeds")
    if not isinstance(embeds, list) or len(embeds) != 1:
        raise SmokeFail("read-back carries other than exactly one embed")
    fault = brand_fault(embeds[0], expected)
    if fault is not None:
        raise SmokeFail("read-back " + fault)
    actual = rendered_text(embeds[0])
    if actual is None or actual != rendered_text(embed):
        raise SmokeFail("read-back title, description or fields do not match")


def latest_message_id(transport, channel_id):
    messages = call_json(transport, "GET",
                         f"/channels/{channel_id}/messages?limit=1")
    if not isinstance(messages, list) or len(messages) > 1:
        raise SmokeFail("channel history read answered without a message list")
    if not messages:
        return None
    newest = messages[0]
    if not isinstance(newest, dict) or not fenced.is_snowflake(newest.get("id")):
        raise SmokeFail("channel history read answered without a valid message id")
    return newest["id"]


def reconcile_uncertain_post(transport, channel_id, application_id, anchor_id):
    removed = 0
    before = None
    anchor = int(anchor_id) if anchor_id is not None else None
    for _ in range(RECONCILE_MAX_PAGES):
        path = f"/channels/{channel_id}/messages?limit={RECONCILE_PAGE_SIZE}"
        # Discord treats `before`/`after`/`around` as mutually exclusive, so the
        # anchor is a stop condition on the walk, never a second cursor.
        if before is not None:
            path += f"&before={before}"
        messages = call_json(transport, "GET", path)
        if not isinstance(messages, list):
            raise SmokeFail("reconciliation read answered without a message list")
        page_oldest = None
        reached_anchor = False
        for message in messages:
            if not isinstance(message, dict):
                raise SmokeFail("reconciliation read answered without message objects")
            if not fenced.is_snowflake(message.get("id")):
                raise SmokeFail("reconciliation read answered without a valid message id")
            message_id = int(message["id"])
            if before is not None and message_id >= int(before):
                raise SmokeFail("reconciliation read answered outside the paged range")
            if page_oldest is None or message_id < page_oldest:
                page_oldest = message_id
            if anchor is not None and message_id <= anchor:
                # History reads are newest-first, so the anchored range
                # is fully inspected once the walk reaches the anchor;
                # older messages predate this attempt and stay.
                reached_anchor = True
                continue
            author = message.get("author")
            if not isinstance(author, dict) or author.get("id") != application_id:
                continue
            call_json(transport, "DELETE",
                      f"/channels/{channel_id}/messages/{message['id']}",
                      expect=(204,))
            removed += 1
        if reached_anchor or len(messages) < RECONCILE_PAGE_SIZE:
            return removed
        before = str(page_oldest)
    raise SmokeFail(
        "reconciliation could not inspect every message newer than the "
        "anchor within the page bound")


def smoke_one(transport, row_name, embed, expected, application_id, channel_id):
    started = time.monotonic()
    message_id = None
    cleanup_failed = False

    def done(result, actual):
        return Row(row_name, result, actual, message_id=message_id,
                   duration_ms=round((time.monotonic() - started) * 1000),
                   cleanup_failed=cleanup_failed)

    payload = {"embeds": [embed], "allowed_mentions": {"parse": []}}
    failure = None

    try:
        anchor_id = latest_message_id(transport, channel_id)
    except SmokeFail as error:
        return done("fail", str(error))
    try:
        posted = call_json(transport, "POST", f"/channels/{channel_id}/messages",
                           payload, expect=(200, 201))
        if not isinstance(posted, dict) or not fenced.is_snowflake(posted.get("id")):
            raise UncertainOutcome("post answered without a valid message id")
        message_id = posted["id"]
        read_back = call_json(
            transport, "GET", f"/channels/{channel_id}/messages/{message_id}")
        assert_message(read_back, embed, expected, application_id, channel_id, message_id)
    except UncertainOutcome as error:
        failure = str(error)
        if message_id is None:
            try:
                removed = reconcile_uncertain_post(
                    transport, channel_id, application_id, anchor_id)
                failure += f"; reconciled uncertain post ({removed} removed)"
            except SmokeFail as reconcile_error:
                cleanup_failed = True
                failure += (f"; uncertain post could not be reconciled "
                            f"({reconcile_error}); a message may remain in "
                            f"the test channel")
    except SmokeFail as error:
        failure = str(error)
    if message_id is not None:
        try:
            call_json(transport, "DELETE",
                      f"/channels/{channel_id}/messages/{message_id}",
                      expect=(204,))
        except SmokeFail as error:
            cleanup_failed = True
            cleanup = f"cleanup delete failed ({error}); message left in the test channel"
            failure = cleanup if failure is None else f"{failure}; {cleanup}"
    if failure is not None:
        return done("fail", failure)
    return done("pass", "read-back branding, text and fields match; message deleted")


def fences(guild_id, token, channel_id):
    try:
        guild = fenced.guild_fence(guild_id)
    except fenced.SmokeError as error:
        raise Refused(str(error))
    if not token:
        raise Refused("refusing: no test bot token given "
                      "($TWO_VOICE_SYNTHETIC_BOT_TOKEN)")
    # A token with whitespace, control or non-ASCII characters (for example
    # a pasted trailing newline) must refuse here: the HTTP layer's header
    # validation exception names the header value, so it must never be
    # reached with a malformed credential.
    if (not isinstance(token, str) or token != token.strip()
            or any(ord(ch) < 33 or ord(ch) > 126 for ch in token)):
        raise Refused("refusing: test bot token is malformed")
    if not channel_id:
        raise Refused("refusing: no staging test channel id given "
                      "($DISCORD_STAGING_HELP_SMOKE_CHANNEL_ID)")
    if not fenced.is_snowflake(channel_id):
        raise Refused("refusing: test channel id is not a canonical snowflake")
    return guild, channel_id


def run(payload_path, guild_id, token, channel_id, transport=None):
    report = Report()
    try:
        guild, channel = fences(guild_id, token, channel_id)
        expected, embeds = load_payloads(payload_path)
    except Refused as error:
        report.refused = str(error)
        return report
    net = transport if transport is not None else make_transport(token)
    try:
        application_id = check_identity(net, guild)
        check_channel(net, channel, guild)
    except SmokeFail as error:
        report.rows.append(Row("preflight", "fail", str(error)))
        return report
    for key in EMBED_KEYS:
        if report.rows and transport is None:
            time.sleep(1.1)
        report.rows.append(
            smoke_one(net, key, embeds[key], expected[key], application_id, channel))
        if report.rows[-1].cleanup_failed:
            break
    return report


def main(argv=None, transport=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--payloads", required=True,
                        help="payload file from the help_embed_smoke_payloads example")
    parser.add_argument(
        "--guild-id",
        default=os.environ.get("DISCORD_STAGING_GUILD_ID", fenced.STAGING_GUILD_ID),
        help="staging guild id (default: $DISCORD_STAGING_GUILD_ID, else the "
             "one admissible staging guild; any other value refuses)")
    parser.add_argument(
        "--channel-id",
        default=os.environ.get("DISCORD_STAGING_HELP_SMOKE_CHANNEL_ID"),
        help="staging test channel id (default: $DISCORD_STAGING_HELP_SMOKE_CHANNEL_ID)")
    parser.add_argument("--evidence", help="write the evidence JSON here")
    args = parser.parse_args(argv)
    token = os.environ.get("TWO_VOICE_SYNTHETIC_BOT_TOKEN", "")
    report = run(args.payloads, args.guild_id, token, args.channel_id,
                 transport=transport)
    if report.refused is not None:
        print(f"REFUSED {report.refused}")
    for row in report.rows:
        print(row.line())
    print(f"VERDICT {report.verdict}")
    if args.evidence:
        Path(args.evidence).write_text(
            json.dumps(report.evidence(), indent=2, sort_keys=True) + "\n")
    return report.exit_code()


if __name__ == "__main__":
    sys.exit(main())
