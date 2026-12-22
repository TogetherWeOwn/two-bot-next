#!/usr/bin/env python3
"""Write every offset change from 2026 through 2037 for the zones the bot knows, from the IANA database.

    pip install tzdata==2026.6 && PYTHONTZPATH= python3 zones.py > evidence/zones.tsv
"""
import re
from datetime import datetime, timezone
from importlib import metadata
from pathlib import Path
from zoneinfo import ZoneInfo

START, END, HOUR = 1_767_225_600, 2_145_916_800, 3_600
source = Path(__file__).resolve().parents[2] / "crates/core/src/voice_time_zone.rs"
table = source.read_text().split("ZONES:", 1)[1].split("];", 1)[0]


def minutes(zone, at):
    return datetime.fromtimestamp(at, timezone.utc).astimezone(zone).utcoffset().total_seconds() / 60


print(f"# tzdata {metadata.version('tzdata')}. Zone, first second, minutes east of UTC.")
for name in re.findall(r'"([A-Za-z_]+/[A-Za-z_/]+)"', table):
    zone = ZoneInfo(name)
    last = None
    for hour in range(START, END, HOUR):
        if minutes(zone, hour) == last:
            continue
        # Offsets change on quarter hours, so look back through the hour that just passed.
        first = next(at for at in range(max(START, hour - HOUR + 900), hour + 1, 900) if minutes(zone, at) != last)
        last = minutes(zone, first)
        print(name, first, f"{last:g}", sep="\t")
