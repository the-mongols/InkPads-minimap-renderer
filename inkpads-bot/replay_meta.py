"""Pure replay header parsing, version validation, display formatting, and embed resolution."""

import json
import logging
import os
import re
import struct
from collections import Counter
from datetime import datetime
from pathlib import Path
from typing import Any, Dict, Optional

logger = logging.getLogger("InkpadsBot")

MAX_REPLAY_HEADER_BYTES = 10 * 1024 * 1024

MAP_DISPLAY_NAMES = {
    "00_CO_ocean": "Ocean",
    "01_solomon_islands": "Solomon Islands",
    "03_big_race": "Big Race",
    "04_Archipelago": "Archipelago",
    "05_Ring": "Ring",
    "08_Neighbors": "Neighbors",
    "08_NE_passage": "Strait",
    "10_NE_big_race": "Big Race",
    "13_Border_Empire": "Empire's Border",
    "13_OC_new_dawn": "New Dawn",
    "14_Atlantic": "The Atlantic",
    "15_NE_north": "North",
    "16_OC_bees_to_honey": "Hotspot",
    "17_NA_fault_line": "Fault Line",
    "18_NE_ice_islands": "Islands of Ice",
    "19_OC_prey": "Trap",
    "20_NE_two_brothers": "Two Brothers",
    "22_tierra_del_fuego": "Land of Fire",
    "23_shards": "Shards",
    "23_Shards": "Shards",
    "25_sea_hope": "Sea of Fortune",
    "28_naval_mission": "Tears of the Desert",
    "33_GH_gold_harbor": "Riprap",
    "33_new_tierra": "Polar",
    "34_OC_guam": "Guam",
    "34_OC_islands": "Islands",
    "35_NE_north_winter": "Northern Lights",
    "37_FC_mountain_range": "Mountain Range",
    "37_Ridge": "Mountain Range",
    "38_Canada": "Shatter",
    "38_J_warrior": "Warrior's Path",
    "40_Okinawa": "Okinawa",
    "41_Conquest": "Trident",
    "42_Neighbors": "Neighbors",
    "44_Path_warrior": "Warrior's Path",
    "45_Zigzag": "Loop",
    "46_Estuary": "Estuary",
    "47_Sleeping_Giant": "Sleeping Giant",
    "50_Gold_harbor": "Haven",
    "51_Greece": "Greece",
    "52_Britain": "Crash Zone Alpha",
    "52_crashed_harbor": "Crash Zone Alpha",
    "53_Shoreside": "Northern Waters",
    "53_waterline": "Waterline",
    "54_Faroe": "The Faroe Islands",
    "55_Seychelles": "Seychelles",
    "56_AngleWings": "Sunset Isle",
    "56_AngelWings": "Angel's Wings",
    "57_RioDeJaneiro": "Raider's Bay",
    "RioDeJaneiro": "Raider's Bay",
    "Canada": "Shatter",
    "Conquest": "Trident",
    "r01_military_navigation": "Riposte",
    "s06_Atoll": "Narai",
}

CN_TEAM_TAGS = {
    "唐宋元明清": "TSYMQ",
    "TSYMQ": "TSYMQ",
    "团子大家族": "CL",
    "CL": "CL",
    "御兽宗": "YuShr",
    "YUSHR": "YuShr",
    "YuShr": "YuShr",
    "TIVAT": "TIVAT",
    "MAJO": "MAJO",
    "QTDD": "QTDD",
    "HFC": "HFC",
    "鸽子窝": "GZW",
    "GZW": "GZW",
}

_MATCH_GROUP_TITLES = {
    "pvp": "Random Battle",
    "ranked": "Ranked Battle",
    "clan": "Clan Battle",
    "cvc": "Clan Battle",
    "cw": "Clan Battle",
    "cooperative": "Co-op Battle",
    "coop": "Co-op Battle",
    "brawl": "Brawl",
    "pve": "Operation",
    "training": "Training Battle",
    "trainingroom": "Training Battle",
    "training_room": "Training Battle",
    "custom": "Training Battle",
    "event": "Event Mode",
}

_GAME_TYPE_TITLES = {
    "randombattle": "Random Battle",
    "standartbattle": "Random Battle",
    "rankedbattle": "Ranked Battle",
    "oldrankedbattle": "Ranked Battle",
    "clanbattle": "Clan Battle",
    "clubbattle": "Clan Battle",
    "cooperativebattle": "Co-op Battle",
    "brawlbattle": "Brawl",
    "pvebattle": "Operation",
    "trainingbattle": "Training Battle",
    "eventbattle": "Event Mode",
}


def parse_version_string(version_str):
    """Parses a version string like '15, 5, 0, 12668706' into a dict."""
    if not version_str:
        return None
    parts = [p.strip() for p in version_str.split(",")]
    if len(parts) < 4:
        return None
    try:
        return {
            "major": int(parts[0]),
            "minor": int(parts[1]),
            "patch": int(parts[2]),
            "build": int(parts[3]),
            "version_tuple": (int(parts[0]), int(parts[1]), int(parts[2])),
            "version_str": f"{parts[0]}.{parts[1]}.{parts[2]}",
        }
    except ValueError:
        return None


def load_game_versions_toml():
    """Reads game_versions.toml line-by-line and maps build_number -> version_string."""
    mapping = {}
    toml_path = Path(__file__).parent.parent / "game_versions.toml"
    if not toml_path.exists():
        toml_path = Path(__file__).parent / "game_versions.toml"
    if toml_path.exists():
        try:
            content = toml_path.read_text(encoding="utf-8")
            current_build = None
            for line in content.splitlines():
                line = line.strip()
                if line.startswith("[versions."):
                    m = re.match(r"\[versions\.(\d+)\]", line)
                    if m:
                        current_build = int(m.group(1))
                elif line.startswith("version") and current_build is not None:
                    m = re.search(r'version\s*=\s*["\']([^"\']+)["\']', line)
                    if m:
                        mapping[current_build] = m.group(1)
                        current_build = None
        except Exception as e:
            logger.warning(f"Could not parse game_versions.toml: {e}")
    return mapping


def get_supported_versions():
    """Scans WOWS_EXTRACTED_DIR and WOWS_PATH/bin to list all supported versions and builds."""
    supported = []

    extracted_dir = os.getenv("WOWS_EXTRACTED_DIR")
    if extracted_dir:
        extracted_path = Path(extracted_dir)
        if extracted_path.exists() and extracted_path.is_dir():
            for p in extracted_path.iterdir():
                if not p.is_dir():
                    continue
                parts = p.name.split("_")
                if len(parts) == 2:
                    v_str, b_str = parts
                    try:
                        v_tuple = tuple(int(x) for x in v_str.split("."))
                        b_num = int(b_str)
                        supported.append({"version": v_tuple, "build": b_num})
                        continue
                    except ValueError:
                        pass
                meta_path = p / "metadata.toml"
                if meta_path.exists():
                    try:
                        version = None
                        build = None
                        with open(meta_path, "r", encoding="utf-8") as f:
                            for line in f:
                                line = line.strip()
                                if line.startswith("version"):
                                    m = re.search(r'version\s*=\s*["\']([^"\']+)["\']', line)
                                    if m:
                                        version = m.group(1)
                                elif line.startswith("build"):
                                    m = re.search(r"build\s*=\s*(\d+)", line)
                                    if m:
                                        build = int(m.group(1))
                        if version and build:
                            v_tuple = tuple(int(x) for x in version.split("."))
                            supported.append({"version": v_tuple, "build": build})
                    except Exception:
                        pass

    wows_path = os.getenv("WOWS_PATH", "C:\\Games\\World_of_Warships")
    if wows_path:
        bin_path = Path(wows_path) / "bin"
        if bin_path.exists() and bin_path.is_dir():
            versions_map = load_game_versions_toml()
            for p in bin_path.iterdir():
                if p.is_dir() and p.name.isdigit():
                    build_num = int(p.name)
                    v_tuple = None
                    if build_num in versions_map:
                        try:
                            v_tuple = tuple(int(x) for x in versions_map[build_num].split("."))
                        except ValueError:
                            pass
                    supported.append({"version": v_tuple, "build": build_num})

    return supported


def validate_replay_version(version_str):
    """Checks if a replay version is supported, older, or newer.
    Returns: (is_supported, error_message, is_newer)
    """
    parsed = parse_version_string(version_str)
    if not parsed:
        return True, None, False

    supported = get_supported_versions()
    if not supported:
        return True, None, False

    replay_build = parsed["build"]
    replay_ver = parsed["version_tuple"]

    if any(s["build"] == replay_build for s in supported):
        return True, None, False

    if replay_ver and any(s["version"] == replay_ver for s in supported if s["version"]):
        return True, None, False

    valid_builds = [s["build"] for s in supported]
    valid_vers = [s["version"] for s in supported if s["version"]]

    is_newer = False
    is_older = False

    if valid_builds:
        if replay_build > max(valid_builds):
            is_newer = True
        elif replay_build < min(valid_builds):
            is_older = True

    if not is_newer and not is_older and valid_vers and replay_ver:
        if replay_ver > max(valid_vers):
            is_newer = True
        elif replay_ver < min(valid_vers):
            is_older = True

    ver_display = parsed["version_str"]
    if is_newer:
        msg = (
            f"This replay is from a newer version of World of Warships (v{ver_display}) than what the renderer "
            "currently supports. The renderer is being updated to support this new build; please check back in a few days!"
        )
        return False, msg, True
    if is_older:
        msg = f"This replay is from an older version of World of Warships (v{ver_display}) which is no longer supported by the renderer."
        return False, msg, False
    msg = f"This replay version (v{ver_display}) is not supported by the renderer."
    return False, msg, False


def parse_replay_header(file_path, max_header_bytes: int = MAX_REPLAY_HEADER_BYTES):
    """Parse the JSON metadata header block from a .wowsreplay file."""
    try:
        with open(file_path, "rb") as f:
            magic = f.read(4)
            if len(magic) < 4 or magic != b"\x12\x32\x34\x11":
                return {}

            block_count_bytes = f.read(4)
            if len(block_count_bytes) < 4:
                return {}

            header_size_bytes = f.read(4)
            if len(header_size_bytes) < 4:
                return {}

            header_size = struct.unpack("I", header_size_bytes)[0]
            if header_size == 0 or header_size > max_header_bytes:
                logger.warning(f"Ignoring replay header with invalid size: {header_size}")
                return {}

            header_json_bytes = f.read(header_size)
            if len(header_json_bytes) < header_size:
                return {}

            header_text = header_json_bytes.decode("utf-8", errors="ignore")
            return json.loads(header_text)
    except Exception as e:
        logger.warning(f"Error parsing replay header: {e}")
        return {}


def clean_ship_name(raw_name):
    if not raw_name:
        return ""
    if "-" in raw_name:
        name = raw_name.split("-", 1)[1]
    elif "_" in raw_name:
        name = raw_name.split("_", 1)[1]
    else:
        name = raw_name
    return name.replace("_", " ").replace("-", " ").title()


def get_map_display_name(raw_map):
    if not raw_map:
        return ""

    key = raw_map
    if key.startswith("spaces/"):
        key = key[7:]

    if key in MAP_DISPLAY_NAMES:
        return MAP_DISPLAY_NAMES[key]

    parts = key.split("_")
    cleaned_parts = [p.capitalize() for p in parts if not p.isdigit()]
    return " ".join(cleaned_parts)


def format_date_time(raw_dt):
    if not raw_dt:
        return ""
    try:
        dt = datetime.strptime(raw_dt, "%d.%m.%Y %H:%M:%S")
        return f"{dt.month}/{dt.day}/{str(dt.year)[-2:]} {dt.strftime('%I:%M %p').lstrip('0')}"
    except Exception:
        return raw_dt


def translate_cn_team_tag(raw: Optional[str]) -> Optional[str]:
    if not raw:
        return raw
    s = str(raw).strip().strip("[]【】()（）").strip()
    s_upper = s.upper()
    if s in CN_TEAM_TAGS:
        return CN_TEAM_TAGS[s]
    if s_upper in CN_TEAM_TAGS:
        return CN_TEAM_TAGS[s_upper]
    for cn_name, tag in CN_TEAM_TAGS.items():
        if not cn_name.isascii() and cn_name in s:
            return tag
    return s


def _extract_raw_marker(stderr_text: str, marker: str) -> str:
    if not stderr_text:
        return ""
    m = re.search(rf"{re.escape(marker)}:\s*([^\r\n]+)", stderr_text)
    if not m:
        return ""
    return re.sub(r"\x1b\[[0-9;]*[a-zA-Z]", "", m.group(1)).strip()


def _extract_team_marker(stderr_text: str, marker: str) -> str:
    cleaned = _extract_raw_marker(stderr_text, marker)
    if not cleaned:
        return ""
    if cleaned.startswith("[") and cleaned.endswith("]"):
        return f"[{translate_cn_team_tag(cleaned[1:-1])}]"
    return translate_cn_team_tag(cleaned)


def extract_winning_team(stderr_text: str) -> str:
    return _extract_team_marker(stderr_text, "WINNING_TEAM")


def extract_team_alpha(stderr_text: str) -> str:
    return _extract_team_marker(stderr_text, "TEAM_ALPHA")


def extract_team_bravo(stderr_text: str) -> str:
    return _extract_team_marker(stderr_text, "TEAM_BRAVO")


def extract_self_player(stderr_text: str) -> str:
    return _extract_raw_marker(stderr_text, "SELF_PLAYER")


def extract_map_name(stderr_text: str) -> str:
    return _extract_raw_marker(stderr_text, "MAP_NAME")


def extract_ship_name(stderr_text: str) -> str:
    return _extract_raw_marker(stderr_text, "SHIP_NAME")


def extract_match_result(stderr_text: str) -> str:
    cleaned = _extract_raw_marker(stderr_text, "MATCH_RESULT")
    if not cleaned:
        return ""
    m = re.match(r"([A-Za-z0-9 ]+)", cleaned)
    return m.group(1).strip() if m else ""


def get_originating_player_display(header: Any, stderr_text: str = "") -> str:
    """Return '[CLAN] Username' (or 'Username') for the replay's originating player."""
    from_renderer = extract_self_player(stderr_text)
    if from_renderer:
        return from_renderer

    if not isinstance(header, dict):
        return ""
    player_name = str(header.get("playerName") or "").strip()
    player_clan = ""

    vehicles = header.get("vehicles", [])
    if isinstance(vehicles, list):
        for v in vehicles:
            if not isinstance(v, dict) or v.get("relation") != 0:
                continue
            raw_clan = v.get("clanTag") or v.get("clanAbbrev") or v.get("clan_tag") or v.get("clan") or ""
            player_clan = str(raw_clan).strip().strip("[]")
            if not player_name:
                player_name = str(v.get("name") or "").strip()
            break

    if not player_name:
        return ""
    if player_clan and not player_name.startswith(f"[{player_clan}]"):
        return f"[{player_clan}] {player_name}"
    return player_name


def resolve_match_outcome(header, stderr_text: str):
    """Determines friendly match outcome (Victory, Defeat, Draw), objective winning team, and embed color."""
    err_text = stderr_text or ""
    winner_name = extract_winning_team(err_text)
    match_result = extract_match_result(err_text)
    team_alpha = extract_team_alpha(err_text)
    team_bravo = extract_team_bravo(err_text)
    f_clan, e_clan = get_team_clans(header)

    if winner_name == "Alpha Team":
        winner_name = team_alpha or (f"[{f_clan}]" if f_clan else "[ALPHA]")
    elif winner_name == "Bravo Team":
        winner_name = team_bravo or (f"[{e_clan}]" if e_clan else "[BRAVO]")

    if match_result:
        outcome = match_result
    elif winner_name:
        self_team = None
        if isinstance(header, dict):
            vehicles = header.get("vehicles", [])
            if isinstance(vehicles, list):
                for v in vehicles:
                    if isinstance(v, dict) and v.get("relation") == 0:
                        self_team = v.get("teamId")
                        break
        alpha_aliases = ("Alpha Team", team_alpha, f"[{f_clan}]" if f_clan else "[ALPHA]")
        if self_team is not None and winner_name in (*alpha_aliases, "Bravo Team", team_bravo, f"[{e_clan}]" if e_clan else "[BRAVO]"):
            winning_team_id = 0 if winner_name in alpha_aliases else 1
            outcome = "Victory" if winning_team_id == self_team else "Defeat"
        elif winner_name == "Draw":
            outcome = "Draw"
        else:
            outcome = "Victory" if winner_name in alpha_aliases else "Defeat"
    else:
        outcome = ""

    if outcome == "Victory":
        embed_color = 0x2ECC71
    elif outcome == "Defeat":
        embed_color = 0xE74C3C
    elif outcome == "Draw":
        embed_color = 0xF1C40F
    else:
        embed_color = 0x95A5A6

    return outcome, winner_name, embed_color


def _resolve_base_battle_type(match_group, game_type, scenario=""):
    group = str(match_group).strip().lower() if match_group else ""
    gtype = str(game_type).strip().lower() if game_type else ""
    scen = str(scenario).strip().lower() if scenario else ""
    combined = f"{group} {gtype} {scen}"

    if "tournament" in combined or "four areas" in combined or "four_areas" in combined or "kots" in combined:
        return "Tournament Battle"
    if "asymmetric" in combined:
        return "Asymmetric Battle"
    if group in _MATCH_GROUP_TITLES:
        return _MATCH_GROUP_TITLES[group]
    if "operation" in gtype or "scenario" in gtype:
        return "Operation"
    if gtype in _GAME_TYPE_TITLES:
        return _GAME_TYPE_TITLES[gtype]
    if match_group:
        return str(match_group).strip().title()
    if game_type:
        return str(game_type).strip().title()
    return ""


def get_battle_type_title(match_group, game_type, scenario=""):
    return _resolve_base_battle_type(match_group, game_type, scenario) or "Battle"


def classify_match_context(header) -> tuple[bool, bool, bool]:
    """Return (is_clan_battle, is_tournament, is_training) from replay header metadata."""
    if not isinstance(header, dict):
        return False, False, False
    match_group = str(header.get("matchGroup", "")).strip().lower()
    game_type = str(header.get("gameType", "")).strip().lower()
    scenario = str(header.get("scenario", "")).strip().lower()
    combined = f"{match_group} {game_type} {scenario}"

    is_clan_battle = any(x in match_group or x in game_type for x in ("clan", "cvc", "cw"))
    is_tournament = (
        "tournament" in combined
        or "four areas" in scenario
        or "four_areas" in scenario
        or "kots" in combined
    )
    is_training = (
        match_group in ("training", "trainingroom", "training_room", "custom")
        or "training" in game_type
    )
    return is_clan_battle, is_tournament, is_training


def get_team_clans(header, min_players=4, allow_underscore_prefix=False):
    """
    Extracts majority clan tag for Team 0 (friendly) and Team 1 (enemy).
    Returns (friendly_clan, enemy_clan), requiring at least min_players per team.
    """
    if not isinstance(header, dict):
        return "", ""
    vehicles = header.get("vehicles", [])
    if not vehicles or not isinstance(vehicles, list):
        return "", ""

    team_clans = {0: Counter(), 1: Counter()}

    for v in vehicles:
        if not isinstance(v, dict):
            continue
        relation = v.get("relation")
        if relation == 3 or v.get("isSpectator") or v.get("shipId") == 0:
            continue
        clan = v.get("clanTag") or v.get("clanAbbrev") or v.get("clan_tag") or v.get("clan")
        name = v.get("name", "")
        if not clan and name.startswith("[") and "]" in name:
            clan = name[1:name.index("]")]
        if not clan and allow_underscore_prefix and "_" in name:
            parts = name.split("_")
            if len(parts) >= 2 and parts[0]:
                clan = parts[0]
        if not clan:
            continue
        clan = str(clan).strip()
        if not clan:
            continue

        team_id = 0 if relation in (0, 1) else 1
        team_clans[team_id][clan] += 1

    f_clan = ""
    if team_clans[0]:
        tag, count = team_clans[0].most_common(1)[0]
        if count >= min_players:
            f_clan = tag

    e_clan = ""
    if team_clans[1]:
        tag, count = team_clans[1].most_common(1)[0]
        if count >= min_players:
            e_clan = tag

    return f_clan, e_clan


def _format_bracket_tag(tag: str) -> str:
    return tag if tag.startswith("[") else f"[{tag}]"


def resolve_render_embed_data(
    header: Dict[str, Any],
    stderr_text: str,
    *,
    is_dual: bool = False,
    mode_name: str = "",
    map_name: str = "",
    ship_name: str = "",
    formatted_dt: str = "",
    opponent_clan: str = "",
    analyzer_f_clan: Optional[str] = None,
    analyzer_e_clan: Optional[str] = None,
    analyzer_result: Optional[str] = None,
) -> Dict[str, Any]:
    """Compute embed title, description line, color, outcome, winner, and clan tags."""
    match_group = header.get("matchGroup", "") if isinstance(header, dict) else ""
    game_type = header.get("gameType", "") if isinstance(header, dict) else ""
    scenario = header.get("scenario", "") if isinstance(header, dict) else ""
    is_clan_battle, is_tournament, is_training = classify_match_context(header)
    is_competitive = is_dual or is_clan_battle or is_tournament or is_training

    outcome, winner_name, embed_color = resolve_match_outcome(header, stderr_text)
    if not outcome and analyzer_result:
        res_upper = str(analyzer_result).strip().upper()
        if res_upper == "VICTORY":
            outcome, embed_color = "Victory", 0x2ECC71
        elif res_upper == "DEFEAT":
            outcome, embed_color = "Defeat", 0xE74C3C
        elif res_upper == "DRAW":
            outcome, embed_color = "Draw", 0xF1C40F

    f_clan, e_clan = "", ""
    team_alpha, team_bravo = "", ""
    has_resolved_tags = False

    if is_competitive:
        team_alpha = extract_team_alpha(stderr_text)
        team_bravo = extract_team_bravo(stderr_text)
        min_p = 2 if (is_tournament or is_clan_battle or is_dual) else 4
        f_clan, e_clan = get_team_clans(
            header,
            min_players=min_p,
            allow_underscore_prefix=(is_tournament or is_dual),
        )
        if not f_clan and analyzer_f_clan:
            f_clan = analyzer_f_clan
        elif not f_clan and team_alpha and team_alpha not in ("[ALPHA]", "Alpha Team"):
            f_clan = team_alpha.strip("[]")
        if not e_clan and analyzer_e_clan:
            e_clan = analyzer_e_clan
        elif not e_clan and opponent_clan and opponent_clan != "N/A":
            e_clan = opponent_clan
        elif not e_clan and team_bravo and team_bravo not in ("[BRAVO]", "Bravo Team"):
            e_clan = team_bravo.strip("[]")

        has_resolved_tags = bool(
            team_alpha and team_bravo
            and team_alpha not in ("[ALPHA]", "Alpha Team")
            and team_bravo not in ("[BRAVO]", "Bravo Team")
        )

    if not winner_name and is_clan_battle:
        if outcome == "Victory" and f_clan:
            winner_name = _format_bracket_tag(f_clan.strip("[]"))
        elif outcome == "Defeat" and e_clan:
            winner_name = _format_bracket_tag(e_clan.strip("[]"))
        elif outcome == "Draw":
            winner_name = "Draw"

    is_scrim = is_competitive and bool(f_clan and e_clan and f_clan.upper() == e_clan.upper())
    show_vs_title = is_clan_battle or is_tournament or is_scrim or (is_training and bool(f_clan and e_clan))
    battle_type_title = get_battle_type_title(match_group, game_type, scenario)
    player_display = get_originating_player_display(header, stderr_text)
    resolved_map = extract_map_name(stderr_text) or map_name
    resolved_ship = extract_ship_name(stderr_text) or ship_name

    if is_competitive and has_resolved_tags:
        embed_title = f"{team_alpha} vs. {team_bravo}"
    elif is_dual:
        t1 = team_alpha if (team_alpha and team_alpha not in ("[ALPHA]", "Alpha Team")) else (_format_bracket_tag(f_clan) if f_clan else "[ALPHA]")
        t2 = team_bravo if (team_bravo and team_bravo not in ("[BRAVO]", "Bravo Team")) else (_format_bracket_tag(e_clan) if e_clan else "[BRAVO]")
        embed_title = f"{t1} vs. {t2}"
    elif show_vs_title:
        prefix = "[Tournament] " if is_tournament else ("[Scrim] " if is_scrim else "")
        if f_clan and e_clan:
            embed_title = f"{prefix}{_format_bracket_tag(f_clan)} vs. {_format_bracket_tag(e_clan)}"
        elif e_clan:
            embed_title = f"{prefix}vs. {_format_bracket_tag(e_clan)}"
        elif is_tournament:
            embed_title = "Tournament Match"
        elif player_display:
            embed_title = f"Clan Battle: {player_display}"
        else:
            embed_title = "Clan Battle"
    else:
        embed_title = f"{battle_type_title}: {player_display}" if player_display else f"{battle_type_title} Render Complete"

    details = []
    if is_dual or is_clan_battle or show_vs_title:
        if mode_name and resolved_map and mode_name.lower() != battle_type_title.lower():
            details.append(f"**{mode_name}:** {resolved_map}")
        elif resolved_map:
            details.append(f"**Map:** {resolved_map}")
        if winner_name and winner_name != "Draw":
            details.append(f"**Victory:** {winner_name}")
        elif winner_name == "Draw":
            details.append("**Outcome:** Draw")
    else:
        if mode_name and resolved_map and mode_name.lower() != battle_type_title.lower():
            details.append(f"**{mode_name}:** {resolved_map}")
        elif resolved_map:
            details.append(f"**Map:** {resolved_map}")

    if not is_dual and not is_clan_battle and resolved_ship:
        details.append(f"**Ship:** {resolved_ship}")
    if formatted_dt:
        details.append(f"**Date:** {formatted_dt}")

    return {
        "embed_title": embed_title,
        "info_line": " | ".join(details),
        "embed_color": embed_color,
        "outcome": outcome,
        "winner_name": winner_name,
        "f_clan": f_clan,
        "e_clan": e_clan,
    }


def _extract_tagged_error(err_text: str, marker: str) -> str:
    """Extract the message following a structured marker tag from renderer stderr."""
    if not err_text:
        return ""
    for line in err_text.splitlines():
        if marker in line:
            _, _, tail = line.partition(f"{marker}:")
            msg = tail.strip()
            if msg:
                return msg
    return ""


def classify_renderer_error(err_text: str, returncode: int) -> tuple[str, int, str]:
    """Map renderer stderr markers to (embed_title, embed_color, user_message)."""
    err_text = err_text or ""
    if "ArenaIdMismatch" in err_text or "arena ID mismatch" in err_text:
        return (
            "Render Failed",
            0xE74C3C,
            "Replays are not from the same match (Arena ID mismatch).",
        )
    for marker, default_msg in (
        (
            "REPLAY_VERSION_NEWER",
            "This replay is from a newer version of World of Warships than what the renderer currently supports. The renderer is being updated to support this new build; please check back in a few days!",
        ),
        (
            "REPLAY_VERSION_OLDER",
            "This replay is from an older version of World of Warships which is no longer supported by the renderer.",
        ),
        (
            "REPLAY_VERSION_UNSUPPORTED",
            "This replay version is not supported by the renderer.",
        ),
    ):
        if marker in err_text:
            msg = _extract_tagged_error(err_text, marker)
            return ("Unsupported Version", 0xE67E22, msg or default_msg)
    for marker in (
        "EXTRACTED_DIR_MISSING",
        "EXTRACTED_DATA_NOT_FOUND",
        "EXTRACTED_VFS_MISSING",
        "ENTITY_SPECS_FAILED",
        "GAME_PARAMS_MISSING",
        "GAME_PARAMS_FAILED",
        "GAME_DATA_LOAD_FAILED",
    ):
        if marker in err_text:
            msg = _extract_tagged_error(err_text, marker)
            return (
                "Game Data Error",
                0xE74C3C,
                f"Game data / VFS load failed ({marker}): {msg}" if msg else f"Game data / VFS load failed ({marker}).",
            )
    return (
        "Render Failed",
        0xE74C3C,
        f"Renderer exited with code {returncode}. Please verify the replay file.",
    )


def get_game_mode_display_name(match_group, game_type, scenario="", logic=""):
    group = str(match_group).strip().lower() if match_group else ""
    gtype = str(game_type).strip().lower() if game_type else ""
    scen = str(scenario).strip().lower() if scenario else ""
    log = str(logic).strip().lower() if logic else ""

    combined = f"{gtype} {scen} {log}"

    if "tournament" in combined or "four areas" in combined or "four_areas" in combined or "kots" in combined:
        return "Tournament Domination"
    if "clandomination" in combined or "clan_domination" in combined or "clan domination" in combined or "cvc_domination" in combined or (group in ("clan", "cvc", "cw") and "domination" in combined):
        return "Clan Domination"
    if "domination" in combined:
        return "Domination"
    if "armsrace" in combined or "arms_race" in combined or "arms race" in combined:
        return "Arms Race"
    if "epicenter" in combined:
        return "Epicenter"
    if "airship" in combined or "escort" in combined:
        return "Airship Escort"
    if "convoy" in combined:
        return "Convoy"
    if "asymmetric" in combined:
        return "Asymmetric Battle"
    if "standard" in combined:
        return "Standard Battle"

    return _resolve_base_battle_type(match_group, game_type, scenario)


def get_opponent_clan(header, min_players=4):
    """Extracts opponent clan tag from replay header vehicles list."""
    if not isinstance(header, dict):
        return ""
    vehicles = header.get("vehicles", [])
    if not vehicles or not isinstance(vehicles, list):
        return ""

    enemy_clan_counts = {}
    all_team_clans = {}

    for v in vehicles:
        if not isinstance(v, dict):
            continue
        relation = v.get("relation")
        if relation == 3 or v.get("isSpectator") or v.get("shipId") == 0:
            continue

        clan = v.get("clanTag") or v.get("clanAbbrev") or v.get("clan_tag") or v.get("clan")
        name = v.get("name", "")
        if not clan and name.startswith("[") and "]" in name:
            clan = name[1:name.index("]")]

        if not clan:
            continue

        clan = str(clan).strip()
        if not clan:
            continue

        if relation == 2:
            enemy_clan_counts[clan] = enemy_clan_counts.get(clan, 0) + 1

        team_id = 0 if relation in (0, 1) else 1
        if team_id not in all_team_clans:
            all_team_clans[team_id] = {}
        all_team_clans[team_id][clan] = all_team_clans[team_id].get(clan, 0) + 1

    if enemy_clan_counts:
        sorted_clans = sorted(enemy_clan_counts.items(), key=lambda x: x[1], reverse=True)
        return sorted_clans[0][0]

    enemy_team = 1
    if enemy_team in all_team_clans and all_team_clans[enemy_team]:
        sorted_clans = sorted(all_team_clans[enemy_team].items(), key=lambda x: x[1], reverse=True)
        return sorted_clans[0][0]

    return ""
