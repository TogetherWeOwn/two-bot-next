#!/usr/bin/env python3
"""Verify or provision the control emojis owned by one TWO Music application."""

import argparse
import base64
import json
import os
from pathlib import Path
import re
import sys
from urllib.error import HTTPError, URLError
from urllib.request import Request

from script_intake import decode_json, no_redirect_opener, read_with_overflow

DISCORD_API = "https://discord.com/api/v10"
TOKEN_ENV = "MUSIC_DISCORD_BOT_TOKEN"
IMAGE_LIMIT = 256 * 1024
RESPONSE_LIMIT = 1024 * 1024
# The card's icon set, one static PNG each in assets/music-emojis. The names are the
# application emoji names, so Discord's name rule (2-32 of A-Za-z0-9_) applies to each.
ASSETS = (
    "AddSong", "AddToQueue", "Artist", "Autoplay", "Browse", "Delete", "DeleteQueue",
    "Disconnect", "History", "HistoryDelete", "Join", "LikedSongs", "LikedSongsAdded",
    "LoopQueue", "LoopQueueEnabled", "LoopSong", "LoopSongEnabled", "Lyrics", "MyLibrary",
    "NowPlaying", "PageBottom", "PageDown", "PageLeft", "PageRight", "PageTop", "PageUp",
    "Pause", "Play", "PlayNext", "Playlist", "PlaylistCreateNew", "PlaylistOptions", "Previous",
    "Private", "Public", "Queue", "QueueResume", "Radio", "RadioGTA", "RadioGenres",
    "RadioLive", "ResetBot", "ReverseOrder", "SeekBack10", "SeekForward30", "Settings",
    "Shuffle", "SkipNext", "SmartShuffle", "SmartShuffleEnabled", "SmartShuffledSong", "Stop",
    "ToggledOff", "ToggledOn", "TopCharts", "Upgrade",
)


class ProvisionError(ValueError):
    pass


def snowflake(value):
    return (isinstance(value, str) and re.fullmatch(r"[1-9][0-9]{0,19}", value) is not None
            and int(value) < 2**64)


def discord_request(token):
    if not re.fullmatch(r"[A-Za-z0-9._-]{1,256}", token):
        raise ProvisionError(f"Set {TOKEN_ENV} to this application's bot token.")
    opener = no_redirect_opener(use_proxy=False)

    def request(path, payload=None):
        data = None if payload is None else json.dumps(payload).encode("utf-8")
        req = Request(f"{DISCORD_API}{path}", data=data, headers={
            "Authorization": f"Bot {token}",
            "Content-Type": "application/json",
            "User-Agent": "DiscordBot (https://github.com/TogetherWeOwn/two-bot-next, 1)",
        })
        try:
            with opener.open(req, timeout=15) as response:
                body = read_with_overflow(response, RESPONSE_LIMIT)
        except HTTPError as error:
            error.close()
            raise ProvisionError(f"Discord returned HTTP {error.code}.") from None
        except (URLError, OSError):
            raise ProvisionError("Discord request failed.") from None
        if len(body) > RESPONSE_LIMIT:
            raise ProvisionError("Discord response exceeded the size limit.")
        try:
            return decode_json(body.decode("utf-8"), max_depth=32)
        except ValueError:
            raise ProvisionError("Discord returned invalid JSON.") from None

    return request


def emoji_record(item, name):
    if (not isinstance(item, dict) or item.get("name") != name
            or not snowflake(item.get("id")) or item.get("animated") is not False):
        raise ProvisionError(f"Discord returned an invalid emoji record for {name}.")
    return item["id"]


def inventory(response):
    items = response.get("items") if isinstance(response, dict) else None
    if not isinstance(items, list) or len(items) > 2000:
        raise ProvisionError("Discord returned an invalid application emoji list.")
    result = {}
    for item in items:
        name = item.get("name") if isinstance(item, dict) else None
        if not isinstance(name, str):
            raise ProvisionError("Discord returned an invalid application emoji name.")
        if name in ASSETS:
            if name in result:
                raise ProvisionError(f"Discord returned multiple application emojis named {name}.")
            result[name] = emoji_record(item, name)
    return result


def image_data(asset_dir, name):
    try:
        with (asset_dir / f"{name}.png").open("rb") as file:
            data = read_with_overflow(file, IMAGE_LIMIT)
    except OSError:
        raise ProvisionError(f"Could not read {name}.png.") from None
    # A PNG starts with IHDR, whose dimensions are big-endian.
    valid = data.startswith(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x80\x00\x00\x00\x80")
    if not valid or len(data) > IMAGE_LIMIT:
        raise ProvisionError(f"{name}.png must be a 128 × 128 PNG of at most 256 KiB.")
    return f"data:image/png;base64,{base64.b64encode(data).decode('ascii')}"


def provision(application_id, request, asset_dir=None):
    if not snowflake(application_id):
        raise ProvisionError("The application ID must be a Discord snowflake.")
    app = request("/applications/@me")
    if not isinstance(app, dict) or app.get("id") != application_id:
        raise ProvisionError("The bot token belongs to a different application.")

    path = f"/applications/{application_id}/emojis"
    found = inventory(request(path))
    missing = [name for name in ASSETS if name not in found]
    if missing and asset_dir is not None:
        uploads = {name: image_data(asset_dir, name) for name in missing}
        created = {}
        for name, image in uploads.items():
            created[name] = emoji_record(request(path, {"name": name, "image": image}), name)
        verified = inventory(request(path))
        if any(verified.get(name) != record for name, record in (found | created).items()):
            raise ProvisionError("Discord's final emoji inventory differs from the verified records.")
        found = verified
        missing = [name for name in ASSETS if name not in found]
    if missing:
        raise ProvisionError(f"Missing application emojis: {', '.join(missing)}.")
    return {application_id: found}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("application_id")
    parser.add_argument("--apply", metavar="ASSET_DIR", type=Path,
                        help="create missing emojis from this directory")
    args = parser.parse_args(argv)
    try:
        result = provision(args.application_id, discord_request(os.environ.get(TOKEN_ENV, "")), args.apply)
    except ProvisionError as error:
        print(error, file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
