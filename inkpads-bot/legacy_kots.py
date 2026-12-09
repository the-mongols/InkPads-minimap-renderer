"""Isolated legacy KOTS tournament JSON listener & dual-render pipeline.

Preserved in a standalone Cog so KOTS tournament logic does not interfere with
active Clan Battles `/render` and bridge code. Only loaded when
`TOURNAMENT_LISTEN_CHANNEL_ID` or `ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER` is configured.
"""

import asyncio
import ipaddress
import json
import logging
import re
import socket
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Optional
from urllib.parse import urlparse

import aiohttp
import discord
from discord.ext import commands

from media_utils import recompress_video_if_needed, run_subprocess_with_timeout
from replay_meta import (
    classify_renderer_error,
    clean_ship_name,
    extract_map_name,
    extract_ship_name,
    extract_team_alpha,
    extract_team_bravo,
    format_date_time,
    get_game_mode_display_name,
    get_map_display_name,
    get_opponent_clan,
    get_team_clans,
    parse_replay_header,
    resolve_match_outcome,
    translate_cn_team_tag,
    validate_replay_version,
)

logger = logging.getLogger("InkpadsBot")


def _is_public_ip(ip_str: str) -> bool:
    try:
        addr = ipaddress.ip_address(ip_str)
    except ValueError:
        return False
    return not (
        addr.is_private
        or addr.is_loopback
        or addr.is_link_local
        or addr.is_multicast
        or addr.is_reserved
        or addr.is_unspecified
    )


def _check_host_allowlist(hostname: str, allowed_hosts: Optional[set[str]] = None) -> bool:
    if not allowed_hosts:
        return True
    host_l = hostname.lower()
    return any(host_l == allowed or host_l.endswith(f".{allowed}") for allowed in allowed_hosts)


async def is_safe_external_url(
    url: str,
    *,
    allowed_hosts: Optional[set[str]] = None,
    getaddrinfo_fn: Optional[Callable] = None,
) -> tuple[bool, str]:
    """Validate an external HTTP(S) URL against scheme, allowlist, and private-IP SSRF checks."""
    if not url or not isinstance(url, str):
        return False, "Empty or invalid URL"
    try:
        parsed = urlparse(url.strip())
    except Exception as exc:
        return False, f"Invalid URL: {exc}"

    if parsed.scheme.lower() not in ("http", "https"):
        return False, f"Unsupported URL scheme: {parsed.scheme}"
    hostname = parsed.hostname
    if not hostname:
        return False, "URL missing hostname"
    if not _check_host_allowlist(hostname, allowed_hosts):
        return False, f"Host '{hostname}' is not in TOURNAMENT_ALLOWED_HOSTS"

    try:
        ipaddress.ip_address(hostname)
        if not _is_public_ip(hostname):
            return False, f"Disallowed non-public IP address: {hostname}"
        return True, ""
    except ValueError:
        pass

    resolve_fn = getaddrinfo_fn or socket.getaddrinfo
    try:
        infos = await asyncio.to_thread(
            resolve_fn,
            hostname,
            parsed.port or (443 if parsed.scheme == "https" else 80),
            type=socket.SOCK_STREAM,
        )
    except OSError as exc:
        return False, f"DNS resolution failed for '{hostname}': {exc}"

    ips = {info[4][0] for info in infos if info and len(info) >= 5 and info[4]}
    if not ips:
        return False, f"No addresses resolved for '{hostname}'"
    for ip_str in ips:
        if not _is_public_ip(ip_str):
            return False, f"Host '{hostname}' resolved to disallowed IP '{ip_str}'"
    return True, ""


@dataclass(frozen=True)
class LegacyKotsConfig:
    temp_dir: Path
    renderer_exe: Optional[Path]
    game_dir: Path
    wows_extracted_dir: Optional[str]
    renderer_font_path: Optional[str]
    force_cpu: bool
    renderer_codec: Optional[str]
    enable_inkpads_layout: bool
    listen_channel_id: Optional[str]
    allow_unrestricted_listener: bool
    allowed_hosts: set[str]
    tournament_roster_path: Optional[str]
    max_replay_download_bytes: int
    renderer_timeout_sec: int
    ffmpeg_timeout_sec: int


class LegacyKotsCog(commands.Cog):
    """Dormant KOTS tournament listener & dual-render processor."""

    def __init__(self, bot: commands.Bot, cfg: LegacyKotsConfig):
        self.bot = bot
        self.cfg = cfg

    @commands.Cog.listener()
    async def on_message(self, message: discord.Message):
        if message.author == self.bot.user:
            return

        if self.cfg.listen_channel_id:
            try:
                listen_ids = [c.strip() for c in str(self.cfg.listen_channel_id).split(",") if c.strip()]
                if str(message.channel.id) not in listen_ids:
                    return
            except Exception:
                return
        elif not self.cfg.allow_unrestricted_listener:
            return

        content = message.content.strip()
        json_text = content
        if (
            not json_text
            or ("{" not in json_text and "replays" not in json_text and "callbackUrl" not in json_text and "callback_url" not in json_text)
        ) and message.attachments:
            for att in message.attachments:
                if att.filename.endswith(".json") or att.content_type == "application/json":
                    try:
                        json_bytes = await att.read()
                        json_text = json_bytes.decode("utf-8", errors="ignore").strip()
                        break
                    except Exception:
                        pass

        if not json_text:
            return

        if not self.cfg.listen_channel_id and "{" not in json_text and "replays" not in json_text and "callbackUrl" not in json_text and "callback_url" not in json_text:
            return

        if "```" in json_text:
            match = re.search(r"```(?:json)?\s*([\s\S]*?)\s*```", json_text)
            if match:
                json_text = match.group(1).strip()

        if not json_text.startswith("{") and "{" in json_text and "}" in json_text:
            s_idx = json_text.find("{")
            e_idx = json_text.rfind("}")
            if s_idx != -1 and e_idx != -1 and e_idx > s_idx:
                json_text = json_text[s_idx:e_idx + 1]

        clean_json_text = re.sub(r",\s*([\]}])", r"\1", json_text)
        try:
            data = json.loads(clean_json_text)
        except Exception:
            try:
                data = json.loads(json_text)
            except Exception as e:
                if self.cfg.listen_channel_id:
                    logger.warning(f"Failed to parse JSON message in tournament channel: {e}. Raw content: {repr(message.content)}")
                return

        callback_url = data.get("callbackUrl") or data.get("callback_url")
        target_channel_id = data.get("targetChannelId") or data.get("target_channel_id")
        replays = data.get("replays", [])

        if not target_channel_id or not replays:
            if self.cfg.listen_channel_id:
                logger.warning("Tournament payload missing required fields (targetChannelId, replays)")
            return

        logger.info(f"Received valid tournament render payload for target channel {target_channel_id} with {len(replays)} replays.")

        task = asyncio.create_task(self.process_tournament_render(message, callback_url, target_channel_id, replays, data=data))
        self.bot.background_tasks.add(task)
        task.add_done_callback(self.bot.background_tasks.discard)

    async def process_tournament_render(
        self,
        message: discord.Message,
        callback_url: str,
        target_channel_id: str,
        replays: list,
        data: dict = None,
    ):
        if not isinstance(data, dict):
            data = {}
        session_id = str(uuid.uuid4())[:8]
        logger.info(f"[{session_id}] Starting tournament render execution.")

        try:
            t_id = int(str(target_channel_id).strip())
        except (ValueError, TypeError):
            logger.error(f"[{session_id}] Invalid target channel ID format: {target_channel_id}")
            return

        target_channel = self.bot.get_channel(t_id)
        if not target_channel:
            try:
                target_channel = await self.bot.fetch_channel(t_id)
            except Exception as e:
                logger.error(f"[{session_id}] Could not resolve target channel {target_channel_id}: {e}")
                return

        green_path = None
        red_path = None
        roster_path = None
        output_path = self.cfg.temp_dir / f"{session_id}.mp4"

        async def _notify_failure(reason: str):
            try:
                await message.remove_reaction("⏳", self.bot.user)
            except Exception:
                pass
            try:
                await message.add_reaction("❌")
            except Exception:
                pass
            if target_channel:
                try:
                    err_embed = discord.Embed(
                        title="Tournament Render Failed",
                        description=f"**Error:** {reason}",
                        color=0xE74C3C,
                    )
                    await target_channel.send(embed=err_embed)
                except Exception as se:
                    logger.warning(f"[{session_id}] Could not post failure embed to target channel: {se}")

        try:
            try:
                await message.add_reaction("⏳")
            except Exception:
                pass

            if callback_url:
                cb_safe, cb_reason = await is_safe_external_url(callback_url, allowed_hosts=self.cfg.allowed_hosts)
                if not cb_safe:
                    logger.warning(f"[{session_id}] Ignoring unsafe callbackUrl '{callback_url}': {cb_reason}")
                    callback_url = None

            async def _get_http_session() -> tuple[aiohttp.ClientSession, bool]:
                if self.bot._http_session and not self.bot._http_session.closed:
                    return self.bot._http_session, False
                return aiohttp.ClientSession(), True

            http_session, owns_session = await _get_http_session()
            try:
                async def _download_replay(idx: int, rdata: Any) -> tuple[int, Optional[Path]]:
                    if isinstance(rdata, str):
                        url = rdata
                        tag = ""
                    elif isinstance(rdata, dict):
                        url = rdata.get("replay") or rdata.get("url") or rdata.get("replay_url") or rdata.get("download_url") or rdata.get("file")
                        tag = str(rdata.get("tag", "")).upper()
                    else:
                        return idx, None

                    if not url:
                        return idx, None

                    safe, reason = await is_safe_external_url(url, allowed_hosts=self.cfg.allowed_hosts)
                    if not safe:
                        logger.error(f"[{session_id}] Rejected replay URL '{url}': {reason}")
                        return idx, None

                    role = "green" if idx == 0 else "red"
                    dest_path = self.cfg.temp_dir / f"{session_id}_{role}.wowsreplay"
                    logger.info(f"[{session_id}] Downloading replay [{tag or role}] from {url}...")
                    headers = {"User-Agent": "InkPads-Bot/1.0 (minimap-renderer)"}
                    try:
                        current_url = url
                        for _redirect in range(4):
                            async with http_session.get(
                                current_url,
                                headers=headers,
                                timeout=aiohttp.ClientTimeout(total=120),
                                allow_redirects=False,
                            ) as resp:
                                if resp.status in (301, 302, 303, 307, 308):
                                    loc = resp.headers.get("Location")
                                    if not loc:
                                        return idx, None
                                    ok, r_reason = await is_safe_external_url(loc, allowed_hosts=self.cfg.allowed_hosts)
                                    if not ok:
                                        logger.error(f"[{session_id}] Rejected redirect URL '{loc}': {r_reason}")
                                        return idx, None
                                    current_url = loc
                                    continue
                                if resp.status != 200:
                                    logger.error(f"[{session_id}] Failed to download replay from {current_url}: status {resp.status}")
                                    return idx, None

                                content_length = resp.headers.get("Content-Length")
                                if content_length and content_length.isdigit() and int(content_length) > self.cfg.max_replay_download_bytes:
                                    logger.error(f"[{session_id}] Replay Content-Length {content_length} exceeds limit {self.cfg.max_replay_download_bytes}.")
                                    return idx, None

                                buf = bytearray()
                                async for chunk in resp.content.iter_chunked(65536):
                                    buf.extend(chunk)
                                    if len(buf) > self.cfg.max_replay_download_bytes:
                                        logger.error(f"[{session_id}] Replay download exceeded {self.cfg.max_replay_download_bytes} bytes.")
                                        return idx, None

                                if len(buf) < 1000:
                                    logger.error(f"[{session_id}] Replay payload from {current_url} is suspiciously small ({len(buf)} bytes).")
                                    return idx, None
                                await asyncio.to_thread(dest_path.write_bytes, bytes(buf))
                                return idx, dest_path
                        logger.error(f"[{session_id}] Too many redirects downloading replay from {url}")
                        return idx, None
                    except Exception as dl_err:
                        logger.error(f"[{session_id}] Exception downloading replay from {url}: {dl_err}")
                        return idx, None

                download_tasks = [_download_replay(idx, r) for idx, r in enumerate(replays[:2])]
                results = await asyncio.gather(*download_tasks)
                for idx, path in results:
                    if idx == 0:
                        green_path = path
                    elif idx == 1:
                        red_path = path
            finally:
                if owns_session:
                    await http_session.close()

            if not green_path or not green_path.exists():
                logger.error(f"[{session_id}] Primary replay download failed or empty.")
                await _notify_failure("Failed to download primary replay file from URL.")
                return

            header = await asyncio.to_thread(parse_replay_header, green_path)
            if not header:
                logger.error(f"[{session_id}] Primary replay {green_path} header is corrupted or unreadable.")
                await _notify_failure("Primary replay file header is corrupted or unreadable.")
                return

            version_str = header.get("clientVersionFromExe", "")
            is_supported, err_msg, _is_newer = await asyncio.to_thread(validate_replay_version, version_str)
            if not is_supported:
                logger.warning(f"[{session_id}] Replay version unsupported: {version_str} - {err_msg}")
                await _notify_failure(err_msg or f"Replay version {version_str} is not supported.")
                return

            if red_path and red_path.exists():
                red_header = await asyncio.to_thread(parse_replay_header, red_path)
                if not red_header:
                    logger.warning(f"[{session_id}] Red replay {red_path} is invalid/corrupt. Falling back to single perspective.")
                    try:
                        red_path.unlink()
                    except Exception:
                        pass
                    red_path = None
                else:
                    red_version = red_header.get("clientVersionFromExe", "")
                    if red_version != version_str:
                        logger.warning(f"[{session_id}] Version mismatch between green ({version_str}) and red ({red_version}) replay. Falling back to single perspective.")
                        try:
                            red_path.unlink()
                        except Exception:
                            pass
                        red_path = None

            self.bot.render_queue.append(session_id)
            try:
                await self.bot.render_semaphore.acquire()
            finally:
                if session_id in self.bot.render_queue:
                    self.bot.render_queue.remove(session_id)

            try:
                has_roster = any(isinstance(r, dict) and (r.get("players") or r.get("tag")) for r in replays)
                if not has_roster and isinstance(data, dict):
                    has_roster = bool(data.get("players") or data.get("teams") or data.get("clans") or data.get("roster"))

                if has_roster:
                    roster_path = self.cfg.temp_dir / f"{session_id}_roster.json"
                    try:
                        roster_path.write_text(json.dumps(data, indent=2), encoding="utf-8")
                        logger.info(f"[{session_id}] Serialized tournament roster mapping to {roster_path}")
                    except Exception as r_err:
                        logger.warning(f"[{session_id}] Failed to write temporary roster JSON: {r_err}")
                        roster_path = None

                cmd = [str(self.cfg.renderer_exe)]
                if self.cfg.wows_extracted_dir:
                    cmd.extend(["--extracted-dir", self.cfg.wows_extracted_dir])
                else:
                    cmd.extend(["-g", str(self.cfg.game_dir)])

                if roster_path and roster_path.exists():
                    cmd.extend(["--roster-json", str(roster_path)])
                elif self.cfg.tournament_roster_path and Path(self.cfg.tournament_roster_path).exists():
                    cmd.extend(["--roster-json", str(self.cfg.tournament_roster_path)])

                guild_limit_bytes = 10 * 1024 * 1024
                if getattr(target_channel, "guild", None):
                    guild_limit_bytes = max(getattr(target_channel.guild, "filesize_limit", guild_limit_bytes), guild_limit_bytes)
                default_max_size_mib = max(8, int((guild_limit_bytes * 0.95) / (1024 * 1024)))
                custom_size_mib = data.get("max_size_mib") or data.get("maxSizeMib")
                target_size_mib = default_max_size_mib
                if custom_size_mib is not None:
                    try:
                        target_size_mib = max(1, int(custom_size_mib))
                    except (ValueError, TypeError):
                        logger.warning(f"[{session_id}] Invalid custom max_size_mib '{custom_size_mib}'; using default {default_max_size_mib}")

                codec = data.get("codec") or self.cfg.renderer_codec
                if codec and str(codec).lower() in ("h264", "h265", "av1"):
                    codec = str(codec).lower()
                else:
                    codec = "h264" if self.cfg.force_cpu else "h265"

                cmd.extend(["-o", str(output_path), "--max-size-mib", str(target_size_mib), "--codec", codec])
                if self.cfg.renderer_font_path:
                    cmd.extend(["--font", self.cfg.renderer_font_path])
                if self.cfg.force_cpu or data.get("cpu_mode") or data.get("force_cpu") or data.get("cpu"):
                    cmd.append("--cpu")
                if data.get("show_trails") or data.get("trails"):
                    cmd.append("--show-trails")
                if data.get("show_ship_config") or data.get("show_config"):
                    cmd.append("--show-ship-config")
                cmd.append(str(green_path))

                if red_path and red_path.exists():
                    layout_opt = "KOTS_DUAL"
                    cmd.extend(["--red-replay", str(red_path), "--kots-layout"])
                else:
                    layout_opt = str(data.get("layout") or data.get("preset") or ("C" if self.cfg.enable_inkpads_layout else "A")).upper()
                    if layout_opt in ("C", "INKPADS"):
                        cmd.extend(["--inkpads-layout", "--aspect-ratio-16-9", "--stats-panel-width", "928"])
                    elif layout_opt in ("B", "WIDESCREEN"):
                        cmd.extend(["--discord-layout", "--aspect-ratio-16-9", "--stats-panel-width", "928"])
                    elif layout_opt in ("D", "KOTS"):
                        cmd.extend(["--kots-layout"])
                    else:
                        cmd.extend(["--discord-layout", "--stats-panel-width", "720"])

                t0_name = data.get("team0_name") or data.get("team0Name")
                t1_name = data.get("team1_name") or data.get("team1Name")

                if not t0_name and len(replays) > 0 and isinstance(replays[0], dict):
                    t0_name = (
                        replays[0].get("tag")
                        or replays[0].get("clan")
                        or replays[0].get("team")
                        or replays[0].get("team_name")
                        or replays[0].get("teamName")
                    )

                if not t1_name and len(replays) > 1 and isinstance(replays[1], dict):
                    t1_name = (
                        replays[1].get("tag")
                        or replays[1].get("clan")
                        or replays[1].get("team")
                        or replays[1].get("team_name")
                        or replays[1].get("teamName")
                    )

                if t0_name:
                    t0_name = translate_cn_team_tag(str(t0_name).strip())
                    cmd.extend(["--team0-name", str(t0_name).strip()])
                if t1_name:
                    t1_name = translate_cn_team_tag(str(t1_name).strip())
                    cmd.extend(["--team1-name", str(t1_name).strip()])

                logger.info(f"[{session_id}] Executing renderer CLI command (layout: {layout_opt}, target: {target_size_mib} MiB)...")
                try:
                    returncode, _stdout, stderr = await run_subprocess_with_timeout(
                        cmd, self.cfg.renderer_timeout_sec, session_id, "Tournament renderer"
                    )
                except TimeoutError:
                    await _notify_failure(f"Renderer timed out after {self.cfg.renderer_timeout_sec} seconds.")
                    return

                if returncode != 0:
                    err_text = stderr.decode("utf-8", errors="ignore")
                    logger.error(f"[{session_id}] Tournament render failed with code {returncode}: {err_text}")
                    _title, _color, fail_msg = classify_renderer_error(err_text, returncode)
                    await _notify_failure(fail_msg)
                    return

                output_path = await recompress_video_if_needed(
                    output_path,
                    session_id,
                    guild_limit_bytes,
                    temp_dir=self.cfg.temp_dir,
                    ffmpeg_timeout_sec=self.cfg.ffmpeg_timeout_sec,
                )

                raw_ship = header.get("playerVehicle", "")
                raw_map = header.get("mapName", "") or header.get("mapDisplayName", "")
                raw_dt = header.get("dateTime", "")
                match_group = header.get("matchGroup", "")
                game_type = header.get("gameType", "")
                scenario = header.get("scenario", "")
                logic = header.get("logic", "") or header.get("gameLogic", "")

                is_dual = bool(red_path and red_path.exists())
                mode_name = get_game_mode_display_name(match_group, game_type, scenario, logic)
                if not mode_name:
                    mode_name = "Tournament Domination" if "kots" in str(match_group).lower() or "tournament" in str(match_group).lower() else "Training Battle"

                ship_name = clean_ship_name(raw_ship)
                map_name = get_map_display_name(raw_map)
                formatted_dt = format_date_time(raw_dt)
                opponent_clan = get_opponent_clan(header, min_players=4)

                err_text = stderr.decode("utf-8", errors="ignore") if stderr else ""
                map_name = extract_map_name(err_text) or map_name
                ship_name = extract_ship_name(err_text) or ship_name
                outcome, winner_name, embed_color = resolve_match_outcome(header, err_text)
                team_alpha = extract_team_alpha(err_text)
                team_bravo = extract_team_bravo(err_text)
                f_clan, e_clan = get_team_clans(header, min_players=2, allow_underscore_prefix=True)

                if not e_clan and opponent_clan and opponent_clan != "N/A":
                    e_clan = opponent_clan

                has_resolved_tags = bool(
                    team_alpha and team_bravo
                    and team_alpha not in ("[ALPHA]", "Alpha Team")
                    and team_bravo not in ("[BRAVO]", "Bravo Team")
                )

                if has_resolved_tags:
                    embed_title = f"{team_alpha} vs. {team_bravo}"
                elif f_clan and e_clan:
                    f_tag = f"[{f_clan}]" if not f_clan.startswith("[") else f_clan
                    e_tag = f"[{e_clan}]" if not e_clan.startswith("[") else e_clan
                    embed_title = f"{f_tag} vs. {e_tag}"
                elif len(replays) >= 2 and isinstance(replays[0], dict) and isinstance(replays[1], dict) and (replays[0].get("tag") or replays[1].get("tag")):
                    r0_tag = replays[0].get("tag") or ""
                    r1_tag = replays[1].get("tag") or ""
                    r0_trans = translate_cn_team_tag(r0_tag) or ""
                    r1_trans = translate_cn_team_tag(r1_tag) or ""
                    clean_r0 = f"[{r0_trans.strip('[]')}]" if r0_trans else (team_alpha or "[ALPHA]")
                    clean_r1 = f"[{r1_trans.strip('[]')}]" if r1_trans else (team_bravo or "[BRAVO]")
                    embed_title = f"{clean_r0} vs. {clean_r1}"
                elif is_dual:
                    r0_tag = replays[0].get("tag") if len(replays) > 0 and isinstance(replays[0], dict) else ""
                    r1_tag = replays[1].get("tag") if len(replays) > 1 and isinstance(replays[1], dict) else ""
                    r0_trans = translate_cn_team_tag(r0_tag) or ""
                    r1_trans = translate_cn_team_tag(r1_tag) or ""
                    clean_r0 = f"[{r0_trans.strip('[]')}]" if r0_trans else ""
                    clean_r1 = f"[{r1_trans.strip('[]')}]" if r1_trans else ""
                    t1 = team_alpha if (team_alpha and team_alpha not in ("[ALPHA]", "Alpha Team")) else (f"[{f_clan}]" if f_clan else (clean_r0 or "[ALPHA]"))
                    t2 = team_bravo if (team_bravo and team_bravo not in ("[BRAVO]", "Bravo Team")) else (f"[{e_clan}]" if e_clan else (clean_r1 or "[BRAVO]"))
                    embed_title = f"{t1} vs. {t2}"
                else:
                    embed_title = "Tournament Match"

                details = []
                if mode_name and map_name:
                    details.append(f"**{mode_name}:** {map_name}")
                elif map_name:
                    details.append(f"**Map:** {map_name}")

                if is_dual:
                    if winner_name and winner_name != "Draw":
                        details.append(f"**Victory:** {winner_name}")
                    elif winner_name == "Draw":
                        details.append("**Outcome:** Draw")
                else:
                    if ship_name:
                        details.append(f"**Ship:** {ship_name}")

                if formatted_dt:
                    details.append(f"**Date:** {formatted_dt}")
                info_line = " | ".join(details)

                embed = discord.Embed(title=embed_title, description=info_line, color=embed_color)
                file = discord.File(output_path, filename=f"tactical_match_{session_id}.mp4")
                posted_msg = await target_channel.send(embed=embed, file=file)
                logger.info(f"[{session_id}] Posted rendered match to target channel {target_channel_id}, message ID: {posted_msg.id}")

                try:
                    await message.remove_reaction("⏳", self.bot.user)
                except Exception:
                    pass
                try:
                    await message.add_reaction("✅")
                except Exception:
                    pass

                if callback_url:
                    cb_session, cb_owns = await _get_http_session()
                    try:
                        cb_params = {
                            "messageId": str(posted_msg.id),
                            "channelId": str(target_channel_id),
                        }
                        if getattr(posted_msg, "guild", None):
                            cb_params["guildId"] = str(posted_msg.guild.id)

                        payload = {
                            "messageId": str(posted_msg.id),
                            "channelId": str(target_channel_id),
                            "guildId": str(posted_msg.guild.id) if getattr(posted_msg, "guild", None) else None,
                            "messageUrl": posted_msg.jump_url,
                            "jumpUrl": posted_msg.jump_url,
                            "winner": winner_name,
                            "teamAlpha": team_alpha,
                            "teamBravo": team_bravo,
                            "matchResult": outcome,
                        }
                        logger.info(f"[{session_id}] Sending callback to {callback_url} with params {cb_params} and payload {payload}")
                        try:
                            async with cb_session.post(
                                callback_url,
                                params=cb_params,
                                json=payload,
                                timeout=aiohttp.ClientTimeout(total=30),
                                allow_redirects=False,
                            ) as cb_resp:
                                cb_text = await cb_resp.text()
                                logger.info(f"[{session_id}] Callback HTTP response status: {cb_resp.status}, body: {cb_text}")

                                if cb_resp.status == 405:
                                    logger.warning(f"[{session_id}] Callback POST returned 405 Method Not Allowed. Retrying with GET...")
                                    async with cb_session.get(
                                        callback_url,
                                        params=cb_params,
                                        timeout=aiohttp.ClientTimeout(total=30),
                                        allow_redirects=False,
                                    ) as get_resp:
                                        get_text = await get_resp.text()
                                        logger.info(f"[{session_id}] GET Callback HTTP status: {get_resp.status}, body: {get_text}")
                        except Exception as cb_err:
                            logger.error(f"[{session_id}] Error sending tournament callback to {callback_url}: {cb_err}")
                    finally:
                        if cb_owns:
                            await cb_session.close()
            finally:
                self.bot.render_semaphore.release()
        except Exception as e:
            logger.exception(f"[{session_id}] Exception in tournament render pipeline: {e}")
            await _notify_failure(f"Internal error: {e}")
        finally:
            compressed_cleanup = self.cfg.temp_dir / f"{session_id}_compressed.mp4"
            for p in (green_path, red_path, output_path, roster_path, compressed_cleanup):
                if p and p.exists():
                    try:
                        p.unlink()
                    except Exception:
                        pass
