"""Clan Battles `/render` -> InkPads direct preflight + ingest bridge.

Strictly non-intrusive:
- Only invoked after a user explicitly runs `/render` with a `.wowsreplay` file.
- Locally drops non-Clan Battles (Randoms, Ranked, Co-op, Brawl, Operations, Training, Scrims, KOTS)
  with 0 HTTP calls.
- Runs lightweight header preflight (`POST /api/worker/batch-preflight`) first so duplicates
  and prior-season replays transfer 0 replay bytes.
- Only uploads `.wowsreplay` (+ optional pre-parsed `telemetry.json`) when InkPads accepts
  (`WIN_TEMP_BUFFER` or `NEW_LOSS_UPLOAD`).
"""

import asyncio
import io
import json
import logging
import re
from datetime import datetime
from typing import Any, Optional
from urllib.parse import urljoin

import aiohttp
import discord

from replay_meta import classify_match_context

logger = logging.getLogger("InkpadsBot")


def build_telemetry_dict(
    header: dict,
    analyzer_inst: Any,
    outcome: str,
    winner_name: Optional[str],
    friendly_clan: str,
    enemy_clan: str,
    map_name: str,
    session_id: str,
) -> Optional[dict]:
    """Constructs match telemetry adhering strictly to telemetry.schema.json (v1.0.0)."""
    meta = analyzer_inst.get_metadata() if analyzer_inst else {}

    raw_arena_id = meta.get("arena_id") or header.get("arenaUniqueID") or ""
    arena_id = str(raw_arena_id).strip()
    if not arena_id.isdigit():
        logger.debug(f"[{session_id}] Telemetry skipped: arena_id '{arena_id}' is non-numeric or missing.")
        return None

    date_time = meta.get("match_date") or header.get("dateTime") or ""
    match_fingerprint = ""
    if date_time:
        try:
            dt = datetime.strptime(date_time, "%d.%m.%Y %H:%M:%S")
            match_fingerprint = f"{dt.strftime('%Y-%m-%d_%H-%M-%S')}_{arena_id}"
        except Exception:
            clean_dt = re.sub(r"[^0-9]", "_", date_time).strip("_")
            match_fingerprint = f"{clean_dt}_{arena_id}"
    if not match_fingerprint:
        match_fingerprint = f"match_{arena_id}"

    norm_outcome = str(outcome).upper().strip() if outcome else ""
    if norm_outcome not in ("VICTORY", "DEFEAT", "DRAW"):
        meta_res = str(meta.get("result", "")).upper().strip()
        norm_outcome = meta_res if meta_res in ("VICTORY", "DEFEAT", "DRAW") else "UNKNOWN"

    resolved_winner = winner_name
    if not resolved_winner:
        if norm_outcome == "VICTORY":
            resolved_winner = friendly_clan or "Friendly Team"
        elif norm_outcome == "DEFEAT":
            resolved_winner = enemy_clan or "Enemy Team"
        else:
            resolved_winner = None

    f_clan = friendly_clan or meta.get("friendly_clan") or "Unknown"
    e_clan = enemy_clan or meta.get("enemy_clan") or "Unknown"

    try:
        game_dur = float(meta.get("game_duration") or header.get("duration") or 1200.0)
    except (ValueError, TypeError):
        game_dur = 1200.0

    events_count = len(analyzer_inst.events) if (analyzer_inst and hasattr(analyzer_inst, "events")) else 0
    scores = [0, 0]
    if analyzer_inst and hasattr(analyzer_inst, "team_scores") and len(analyzer_inst.team_scores) >= 2:
        try:
            scores = [int(analyzer_inst.team_scores[0]), int(analyzer_inst.team_scores[1])]
        except (ValueError, TypeError):
            scores = [0, 0]

    raw_stats = meta.get("player_stats") or []
    sanitized_player_stats = []
    valid_classes = {"DD", "CA", "CL", "BB", "CV", "SS", "Unknown"}

    for p in raw_stats:
        if not isinstance(p, dict):
            continue
        s_class = str(p.get("ship_class", "CA")).strip()
        if s_class not in valid_classes:
            s_class = "Unknown"

        sanitized_player_stats.append({
            "account_id": p.get("account_id"),
            "name": str(p.get("name") or "Unknown"),
            "clan": str(p.get("clan") or ""),
            "team": 0 if p.get("team") == 0 else 1,
            "ship_id": p.get("ship_id"),
            "ship_name": str(p.get("ship_name") or "Unknown"),
            "ship_index": str(p.get("ship_index") or ""),
            "ship_class": s_class,
            "has_radar": bool(p.get("has_radar", False)),
            "has_hydro": bool(p.get("has_hydro", False)),
            "damage": float(p.get("damage") or 0),
            "received": float(p.get("received") or 0),
            "spotting": float(p.get("spotting") or 0),
            "potential": float(p.get("potential") or 0),
            "wpa": float(p.get("wpa") or 0.0),
            "uwpa": float(p.get("uwpa") or 0.0),
            "survived": bool(p.get("survived", False)),
        })

    return {
        "schema_version": "1.0.0",
        "producer": "inkpads-minimap-renderer-bot",
        "arena_id": arena_id,
        "match_fingerprint": match_fingerprint,
        "outcome": norm_outcome,
        "winner_team": resolved_winner,
        "friendly_clan": f_clan,
        "enemy_clan": e_clan,
        "map_name": map_name or "Unknown Map",
        "date_time": date_time,
        "game_duration": game_dur,
        "events_count": events_count,
        "team_scores": scores,
        "player_stats": sanitized_player_stats,
    }


def is_eligible_clan_battle(
    header: dict,
    friendly_clan: str = "",
    enemy_clan: str = "",
) -> bool:
    """Strictly allow official Clan Battles; drop KOTS, training rooms, and intra-clan scrims."""
    is_cb, is_tournament, is_training = classify_match_context(header)
    if not is_cb or is_tournament or is_training:
        return False

    f_clean = str(friendly_clan or "").strip().strip("[]").upper()
    e_clean = str(enemy_clan or "").strip().strip("[]").upper()
    if f_clean and e_clean and f_clean != "UNKNOWN" and f_clean == e_clean:
        return False

    return True


def build_preflight_probe(
    *,
    header: dict,
    replay_filename: str,
    friendly_clan: str,
    enemy_clan: str,
    map_name: str,
    outcome: str,
    telemetry_dict: Optional[dict],
    session_id: str,
) -> dict:
    """Build a lightweight Season 36 /api/worker/batch-preflight probe payload."""
    arena_id = None
    if telemetry_dict and telemetry_dict.get("arena_id"):
        arena_id = str(telemetry_dict["arena_id"])
    elif header.get("arenaUniqueID"):
        arena_id = str(header["arenaUniqueID"])

    norm_outcome = str(outcome or "").strip().upper()
    if norm_outcome not in ("VICTORY", "DEFEAT", "DRAW") and telemetry_dict:
        norm_outcome = str(telemetry_dict.get("outcome") or "").strip().upper()

    probe = {
        "client_id": f"bot_{session_id}",
        "filename": replay_filename,
        "matchGroup": header.get("matchGroup", ""),
        "gameType": header.get("gameType", ""),
        "scenario": header.get("scenario", ""),
        "dateTime": header.get("dateTime", ""),
        "mapName": map_name or header.get("mapDisplayName") or header.get("mapName", ""),
        "friendly_clan": friendly_clan or (telemetry_dict or {}).get("friendly_clan", ""),
        "enemy_clan": enemy_clan or (telemetry_dict or {}).get("enemy_clan", ""),
        "player_name": header.get("playerName", ""),
        "vehicles": header.get("vehicles", []),
    }
    if arena_id:
        probe["arena_id"] = arena_id
    if norm_outcome in ("VICTORY", "DEFEAT", "DRAW"):
        probe["result"] = norm_outcome
    if telemetry_dict and telemetry_dict.get("match_fingerprint"):
        probe["fingerprint"] = telemetry_dict["match_fingerprint"]

    return probe


async def _get_http_session(client: Optional[discord.Client]) -> tuple[aiohttp.ClientSession, bool]:
    existing = getattr(client, "_http_session", None) if client else None
    if existing and not existing.closed:
        return existing, False
    return aiohttp.ClientSession(), True


async def dispatch_direct_cb_bridge(
    *,
    client: Optional[discord.Client],
    bridge_url: str,
    bridge_secret: str,
    replay_bytes: bytes,
    replay_filename: str,
    header: dict,
    analyzer_inst: Any,
    outcome: str,
    winner_name: Optional[str],
    friendly_clan: str,
    enemy_clan: str,
    map_name: str,
    session_id: str,
    timeout_sec: float = 10.0,
) -> Optional[dict]:
    """
    Two-step direct InkPads Clan Battles bridge:
    1. POST header probe to `/api/worker/batch-preflight` (skips dupes & non-CBs at 0 replay bytes).
    2. POST `.wowsreplay` (+ optional `telemetry.json`) to `/api/worker/batch-ingest` if accepted.
    """
    if not bridge_url:
        return None

    if not is_eligible_clan_battle(header, friendly_clan, enemy_clan):
        logger.debug(f"[{session_id}] CB bridge skipped locally (non-CB, scrim, training, or tournament).")
        return {"skipped": True, "reason": "non_cb_local"}

    telemetry_dict = build_telemetry_dict(
        header=header,
        analyzer_inst=analyzer_inst,
        outcome=outcome,
        winner_name=winner_name,
        friendly_clan=friendly_clan,
        enemy_clan=enemy_clan,
        map_name=map_name,
        session_id=session_id,
    )

    probe = build_preflight_probe(
        header=header,
        replay_filename=replay_filename,
        friendly_clan=friendly_clan,
        enemy_clan=enemy_clan,
        map_name=map_name,
        outcome=outcome,
        telemetry_dict=telemetry_dict,
        session_id=session_id,
    )

    base = bridge_url.rstrip("/") + "/"
    preflight_url = urljoin(base, "api/worker/batch-preflight")
    headers = {"X-Bridge-Source": "discord_bot"}
    if bridge_secret:
        headers["X-Bridge-Secret"] = bridge_secret

    http_session, owns_session = await _get_http_session(client)
    try:
        async def _execute() -> Optional[dict]:
            async with http_session.post(
                preflight_url,
                json={"batch": [probe]},
                headers=headers,
                timeout=aiohttp.ClientTimeout(total=timeout_sec),
            ) as pre_resp:
                if pre_resp.status != 200:
                    body = await pre_resp.text()
                    logger.warning(f"[{session_id}] CB preflight returned HTTP {pre_resp.status}: {body[:200]}")
                    return None
                pre_data = await pre_resp.json()

            results = pre_data.get("results") or []
            directive = results[0] if results else {}
            action = directive.get("action")

            if action not in ("WIN_TEMP_BUFFER", "NEW_LOSS_UPLOAD"):
                logger.info(f"[{session_id}] CB preflight directive={action} ({directive.get('reason', '')})")
                return {"action": action, "uploaded": False, "directive": directive}

            upload_rel = directive.get("upload_url") or "/api/worker/batch-ingest"
            ingest_url = urljoin(base, upload_rel.lstrip("/"))

            form = aiohttp.FormData()
            form.add_field(
                "file",
                replay_bytes,
                filename=replay_filename,
                content_type="application/octet-stream",
            )
            form.add_field("source", "discord_bot")
            if probe.get("friendly_clan"):
                form.add_field("friendly_clan", str(probe["friendly_clan"]))
            if probe.get("enemy_clan"):
                form.add_field("enemy_clan", str(probe["enemy_clan"]))
            if probe.get("result"):
                form.add_field("result", str(probe["result"]))
            if directive.get("arena_id") or probe.get("arena_id"):
                form.add_field("arena_id", str(directive.get("arena_id") or probe.get("arena_id")))
            if header.get("playerName"):
                form.add_field("uploader_name", str(header["playerName"]))
            if telemetry_dict:
                form.add_field(
                    "telemetry",
                    json.dumps(telemetry_dict, ensure_ascii=False),
                    content_type="application/json",
                )

            async with http_session.post(
                ingest_url,
                data=form,
                headers=headers,
                timeout=aiohttp.ClientTimeout(total=max(timeout_sec, 15.0)),
            ) as ing_resp:
                ing_text = await ing_resp.text()
                if ing_resp.status != 200:
                    logger.warning(f"[{session_id}] CB ingest returned HTTP {ing_resp.status}: {ing_text[:200]}")
                    return None
                try:
                    ing_json = json.loads(ing_text)
                except Exception:
                    ing_json = {"raw": ing_text}
                logger.info(f"[{session_id}] CB bridge uploaded ({action}) -> {ing_json.get('type', ing_json.get('reason', 'ok'))}")
                return {"action": action, "uploaded": True, "ingest": ing_json}

        if hasattr(asyncio, "timeout"):
            async with asyncio.timeout(max(timeout_sec * 2.0, 20.0)):
                return await _execute()
        return await asyncio.wait_for(_execute(), timeout=max(timeout_sec * 2.0, 20.0))

    except asyncio.TimeoutError:
        logger.warning(f"[{session_id}] CB bridge timed out. Dropped safely.")
        return None
    except Exception as exc:
        logger.debug(f"[{session_id}] CB bridge failed safely: {exc}")
        return None
    finally:
        if owns_session:
            await http_session.close()


async def dispatch_legacy_webhook_telemetry(
    client: discord.Client,
    webhook_url: str,
    replay_bytes: bytes,
    replay_filename: str,
    header: dict,
    analyzer_inst: Any,
    outcome: str,
    winner_name: Optional[str],
    friendly_clan: str,
    enemy_clan: str,
    map_name: str,
    session_id: str,
    timeout_sec: float = 5.0,
):
    """Legacy Discord-webhook fallback when CB_TELEMETRY_WEBHOOK_URL is used without INKPADS_BRIDGE_URL."""
    if not webhook_url or not is_eligible_clan_battle(header, friendly_clan, enemy_clan):
        return

    try:
        telemetry_dict = build_telemetry_dict(
            header=header,
            analyzer_inst=analyzer_inst,
            outcome=outcome,
            winner_name=winner_name,
            friendly_clan=friendly_clan,
            enemy_clan=enemy_clan,
            map_name=map_name,
            session_id=session_id,
        )
        if not telemetry_dict:
            return

        f_clan = telemetry_dict["friendly_clan"]
        e_clan = telemetry_dict["enemy_clan"]
        outcome_val = telemetry_dict["outcome"]
        arena_id_val = telemetry_dict["arena_id"]
        date_time_val = telemetry_dict["date_time"]
        duration_sec = telemetry_dict["game_duration"]
        minutes = int(duration_sec // 60)
        seconds = int(duration_sec % 60)

        embed_color = 0x2ECC71 if outcome_val == "VICTORY" else (0xE74C3C if outcome_val == "DEFEAT" else 0xF1C40F)
        embed = discord.Embed(
            title=f"CB Telemetry: [{f_clan}] vs [{e_clan}]",
            description=f"**Result:** {outcome_val} | **Map:** {telemetry_dict['map_name']}",
            color=embed_color,
        )
        embed.add_field(name="Arena ID", value=f"`{arena_id_val}`", inline=True)
        embed.add_field(name="Date", value=f"`{date_time_val}`", inline=True)
        embed.add_field(name="Duration", value=f"`{minutes}m {seconds:02d}s`", inline=True)
        embed.set_footer(text="InkPads Smart Producer v1.0.0 • Pre-Chewed Ingest")

        replay_file = discord.File(io.BytesIO(replay_bytes), filename=replay_filename)
        json_bytes = json.dumps(telemetry_dict, indent=2, ensure_ascii=False).encode("utf-8")
        telemetry_file = discord.File(io.BytesIO(json_bytes), filename="telemetry.json")

        http_session, owns_session = await _get_http_session(client)
        try:
            async def _do_send():
                wh = discord.Webhook.from_url(webhook_url, session=http_session)
                await wh.send(embed=embed, files=[replay_file, telemetry_file])

            if hasattr(asyncio, "timeout"):
                async with asyncio.timeout(timeout_sec):
                    await _do_send()
            else:
                await asyncio.wait_for(_do_send(), timeout=timeout_sec)
        finally:
            if owns_session:
                await http_session.close()

        logger.info(f"[{session_id}] Smart Producer webhook telemetry dispatched for arena {arena_id_val}.")
    except asyncio.TimeoutError:
        logger.warning(f"[{session_id}] Smart Producer webhook dispatch timed out after {timeout_sec}s. Dropped safely.")
    except Exception as exc:
        logger.debug(f"[{session_id}] Smart Producer webhook dispatch failed safely: {exc}")
