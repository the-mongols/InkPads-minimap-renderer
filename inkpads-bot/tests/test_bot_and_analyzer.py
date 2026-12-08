import asyncio
import json
import os
import socket
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

BOT_DIR = Path(__file__).resolve().parent.parent
if str(BOT_DIR) not in sys.path:
    sys.path.insert(0, str(BOT_DIR))

import analyzer
import bot


class TestBotSecurityAndHelpers(unittest.TestCase):
    def test_is_safe_external_url_rejects_bad_schemes_and_private_ips(self):
        bad_urls = [
            "",
            "file:///etc/passwd",
            "ftp://example.com/replay.wowsreplay",
            "http://127.0.0.1/replay",
            "https://10.0.0.1/cb",
            "https://169.254.169.254/latest/meta-data",
            "https://192.168.1.50/test",
            "http://[::1]/test",
        ]
        for url in bad_urls:
            ok, _reason = asyncio.run(bot.is_safe_external_url(url))
            self.assertFalse(ok, f"Expected URL to be rejected: {url}")

    def test_is_safe_external_url_checks_dns_resolution(self):
        private_addr = [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("127.0.0.1", 443))]
        with mock.patch("bot.socket.getaddrinfo", return_value=private_addr):
            ok, _ = asyncio.run(bot.is_safe_external_url("https://evil.example/replay"))
            self.assertFalse(ok)

        public_addr = [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("93.184.216.34", 443))]
        with mock.patch("bot.socket.getaddrinfo", return_value=public_addr):
            ok, reason = asyncio.run(bot.is_safe_external_url("https://wows-tournaments.com/api/replay"))
            self.assertTrue(ok, reason)

    def test_is_safe_external_url_respects_allowlist(self):
        public_addr = [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("93.184.216.34", 443))]
        with mock.patch.object(bot, "TOURNAMENT_ALLOWED_HOSTS", {"wows-tournaments.com"}), \
             mock.patch("bot.socket.getaddrinfo", return_value=public_addr):
            ok_good, _ = asyncio.run(bot.is_safe_external_url("https://api.wows-tournaments.com/cb"))
            ok_bad, _ = asyncio.run(bot.is_safe_external_url("https://other.example.com/cb"))
            self.assertTrue(ok_good)
            self.assertFalse(ok_bad)

    def test_parse_replay_header_guards_oversized_and_invalid_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "bad_magic.wowsreplay"
            p.write_bytes(b"\x00\x00\x00\x00\x01\x00\x00\x00\x02\x00\x00\x00{}")
            self.assertEqual(bot.parse_replay_header(p), {})

            oversized = Path(tmp) / "oversized.wowsreplay"
            oversized.write_bytes(b"\x12\x32\x34\x11" + struct.pack("<II", 1, bot.MAX_REPLAY_HEADER_BYTES + 1) + b"{}")
            self.assertEqual(bot.parse_replay_header(oversized), {})

            valid = Path(tmp) / "valid.wowsreplay"
            payload = json.dumps({"playerVehicle": "PASB110-Vermont"}).encode("utf-8")
            valid.write_bytes(b"\x12\x32\x34\x11" + struct.pack("<II", 1, len(payload)) + payload)
            self.assertEqual(bot.parse_replay_header(valid), {"playerVehicle": "PASB110-Vermont"})

    def test_cn_tag_and_map_display_name(self):
        self.assertEqual(bot.translate_cn_team_tag("[唐宋元明清]"), "TSYMQ")
        self.assertEqual(bot.translate_cn_team_tag("【团子大家族】"), "CL")
        self.assertEqual(bot.translate_cn_team_tag("tivat"), "TIVAT")
        self.assertEqual(bot.get_map_display_name("spaces/22_tierra_del_fuego"), "Land of Fire")

    def test_recompress_missing_ffmpeg_keeps_original(self):
        with tempfile.TemporaryDirectory() as tmp:
            orig = Path(tmp) / "clip.mp4"
            orig.write_bytes(b"x" * 2048)
            with mock.patch("bot.asyncio.create_subprocess_exec", side_effect=FileNotFoundError):
                res = asyncio.run(bot._recompress_video_if_needed(orig, "sess1", 100))
            self.assertEqual(res, orig)
            self.assertTrue(orig.exists())


class TestAnalyzerTimeouts(unittest.TestCase):
    def test_run_replayshark_kills_timed_out_process(self):
        ra = analyzer.ReplayAnalyzer("nonexistent.wowsreplay")
        fake_proc = mock.MagicMock()
        fake_proc.communicate.side_effect = subprocess.TimeoutExpired(cmd=["replayshark"], timeout=1)
        with mock.patch("analyzer.subprocess.Popen", return_value=fake_proc):
            objs = ra._run_replayshark()
        self.assertEqual(objs, [])
        fake_proc.kill.assert_called_once()
        fake_proc.wait.assert_called_once()

    def test_resolve_ship_names_preserves_canonical_ship_id_and_consumables(self):
        with tempfile.TemporaryDirectory() as tmp:
            replay_path = Path(tmp) / "s36_test.wowsreplay"
            header = {
                "playerName": "CaptainTest",
                "mapDisplayName": "North",
                "dateTime": "08.12.2026 20:15:00",
                "gameType": "ClanBattle",
                "matchGroup": "clan",
                "scenario": "Domination_Clan",
                "vehicles": [
                    {"id": 1001234567, "name": "CaptainTest", "relation": 0, "shipId": 4282267632}
                ],
            }
            payload = json.dumps(header).encode("utf-8")
            replay_path.write_bytes(b"\x12\x32\x34\x11" + struct.pack("<II", 1, len(payload)) + payload)

            ra = analyzer.ReplayAnalyzer(str(replay_path))
            ra.consumables_dict["4282267632"] = {"name": "PASC020_Des_Moines", "has_radar": True, "has_hydro": True}
            ra.ships[500] = {
                "name": "CaptainTest",
                "team": 0,
                "clan": "KITED",
                "ship_id": 268855681,  # non-canonical session entity id
                "spa_id": 1001234567,
                "ship_name": "Unknown",
                "ship_index": "",
                "ship_class": "CA",
                "has_radar": True,
                "has_hydro": True,
            }
            ra._acct_to_eid[1001234567] = 500

            fake_proc = mock.MagicMock()
            fake_proc.communicate.return_value = (
                json.dumps({
                    "account_id": 1001234567,
                    "ship_id": 4282267632,
                    "ship_name": "Des Moines",
                    "ship_index": "PASC020",
                }) + "\n",
                "",
            )
            with mock.patch("analyzer.subprocess.Popen", return_value=fake_proc):
                ra._resolve_ship_names()

            self.assertEqual(ra.ships[500]["ship_id"], 4282267632)
            self.assertEqual(ra.ships[500]["ship_name"], "Des Moines")
            self.assertTrue(ra.ships[500]["has_radar"])
            self.assertTrue(ra.ships[500]["has_hydro"])

            meta = ra.get_metadata()
            self.assertEqual(meta["map"], "North")
            self.assertEqual(meta["date_time"], "08.12.2026 20:15:00")
            self.assertEqual(meta["game_type"], "ClanBattle")
            self.assertEqual(meta["match_group"], "clan")
            self.assertEqual(meta["player_stats"][0]["ship_id"], 4282267632)
            self.assertTrue(meta["player_stats"][0]["has_radar"])
            self.assertTrue(meta["player_stats"][0]["has_hydro"])


class TestRandomsAndClanTagIsolation(unittest.TestCase):
    def test_get_team_clans_ignores_underscore_usernames_and_small_divs_by_default(self):
        header = {
            "matchGroup": "pvp",
            "gameType": "RandomBattle",
            "vehicles": [
                {"relation": 0, "shipId": 1, "name": "The_Mongols", "clanTag": "KITED"},
                {"relation": 1, "shipId": 2, "name": "Buddy_One", "clanTag": "KITED"},
                {"relation": 1, "shipId": 3, "name": "Solo_Guy"},
                {"relation": 2, "shipId": 4, "name": "Enemy_Alpha", "clanTag": "FOO"},
                {"relation": 2, "shipId": 5, "name": "Enemy_Beta", "clanTag": "FOO"},
            ],
        }
        self.assertEqual(bot.get_team_clans(header), ("", ""))

    def test_resolve_render_embed_data_keeps_randoms_title_even_with_divisions_and_tags(self):
        header = {
            "matchGroup": "pvp",
            "gameType": "RandomBattle",
            "playerName": "The_Mongols",
            "vehicles": [
                {"relation": 0, "shipId": 1, "name": "The_Mongols", "clanTag": "KITE"},
                {"relation": 1, "shipId": 2, "name": "Buddy_One", "clanTag": "KITE"},
                {"relation": 2, "shipId": 3, "name": "Enemy_One", "clanTag": "RED"},
                {"relation": 2, "shipId": 4, "name": "Enemy_Two", "clanTag": "RED"},
            ],
        }
        stderr_text = (
            "TEAM_ALPHA: [KITE]\n"
            "TEAM_BRAVO: [RED]\n"
            "SELF_PLAYER: [KITE] The_Mongols\n"
            "WINNING_TEAM: [KITE]\n"
            "MATCH_RESULT: Victory\n"
        )
        res = bot.resolve_render_embed_data(
            header=header,
            stderr_text=stderr_text,
            is_dual=False,
            mode_name="Domination",
            map_name="Northern Lights",
            ship_name="Akizuki",
            formatted_dt="11/27/26 2:31 PM",
        )
        self.assertEqual(res["embed_title"], "Random Battle: [KITE] The_Mongols")
        self.assertEqual(res["embed_color"], 0x2ECC71)
        self.assertEqual(res["f_clan"], "")
        self.assertEqual(res["e_clan"], "")
        self.assertIn("**Domination:** Northern Lights", res["info_line"])
        self.assertIn("**Ship:** Akizuki", res["info_line"])

    def test_resolve_render_embed_data_general_player_display_fallbacks(self):
        # Clanless player from renderer SELF_PLAYER
        res_clanless = bot.resolve_render_embed_data(
            header={"matchGroup": "ranked", "gameType": "RankedBattle", "playerName": "SoloCaptain"},
            stderr_text="SELF_PLAYER: SoloCaptain\nMATCH_RESULT: Defeat\n",
            mode_name="Domination",
            map_name="Trident",
            ship_name="Kleber",
            formatted_dt="11/27/26 3:00 PM",
        )
        self.assertEqual(res_clanless["embed_title"], "Ranked Battle: SoloCaptain")
        self.assertEqual(res_clanless["embed_color"], 0xE74C3C)

        # Fallback to header playerName when renderer SELF_PLAYER is absent
        res_header_fallback = bot.resolve_render_embed_data(
            header={"matchGroup": "pvp", "gameType": "RandomBattle", "playerName": "FallbackUser"},
            stderr_text="MATCH_RESULT: Victory\n",
            mode_name="Standard Battle",
            map_name="Ocean",
        )
        self.assertEqual(res_header_fallback["embed_title"], "Random Battle: FallbackUser")

    def test_resolve_render_embed_data_formats_clan_battle_and_dual_render(self):
        cb_header = {
            "matchGroup": "clan",
            "gameType": "ClanBattle",
            "vehicles": [
                {"relation": 0, "shipId": 1, "name": "P1", "clanTag": "RAIN"},
                {"relation": 1, "shipId": 2, "name": "P2", "clanTag": "RAIN"},
                {"relation": 2, "shipId": 3, "name": "E1", "clanTag": "OMNI"},
                {"relation": 2, "shipId": 4, "name": "E2", "clanTag": "OMNI"},
            ],
        }
        res_cb = bot.resolve_render_embed_data(
            header=cb_header,
            stderr_text="TEAM_ALPHA: [RAIN]\nTEAM_BRAVO: [OMNI]\nWINNING_TEAM: [RAIN]\nMATCH_RESULT: Victory\n",
            is_dual=False,
            mode_name="Clan Domination",
            map_name="North",
        )
        self.assertEqual(res_cb["embed_title"], "[RAIN] vs. [OMNI]")
        self.assertIn("**Victory:** [RAIN]", res_cb["info_line"])

    def test_operations_events_asymmetric_and_unknown_outcome_scenarios(self):
        # Operation: deduplicates "Operation" on line 2 and prefers renderer MAP_NAME/SHIP_NAME
        op_header = {"matchGroup": "pve", "gameType": "PVEBattle", "playerName": "OpPlayer"}
        op_mode = bot.get_game_mode_display_name("pve", "PVEBattle", "Scenario_Newport")
        op_res = bot.resolve_render_embed_data(
            header=op_header,
            stderr_text="SELF_PLAYER: [CLAN] OpPlayer\nMAP_NAME: Defense of Naval Station Newport\nSHIP_NAME: S-189\n",
            mode_name=op_mode,
            map_name="S01 Naval Base",
            ship_name="S 189",
        )
        self.assertEqual(op_res["embed_title"], "Operation: [CLAN] OpPlayer")
        self.assertEqual(op_res["embed_color"], 0x95A5A6)
        self.assertIn("**Map:** Defense of Naval Station Newport", op_res["info_line"])
        self.assertIn("**Ship:** S-189", op_res["info_line"])
        self.assertNotIn("**Operation:**", op_res["info_line"])

        # Asymmetric under event matchGroup + gameType-only fallback
        self.assertEqual(bot.get_battle_type_title("event", "EventBattle", "Asymmetric_1"), "Asymmetric Battle")
        self.assertEqual(bot.get_battle_type_title("", "RankedBattle", ""), "Ranked Battle")
        self.assertEqual(bot.get_game_mode_display_name("", "BrawlBattle", ""), "Brawl")

        # Single-replay tournament uses mode/map + Victory team tag rather than "Victory: Map"
        t_header = {
            "matchGroup": "training",
            "gameType": "TrainingBattle",
            "scenario": "Tournament_Domination",
            "vehicles": [
                {"relation": 0, "shipId": 1, "name": "RAIN_A", "clanTag": "RAIN"},
                {"relation": 1, "shipId": 2, "name": "RAIN_B", "clanTag": "RAIN"},
                {"relation": 2, "shipId": 3, "name": "OMNI_A", "clanTag": "OMNI"},
                {"relation": 2, "shipId": 4, "name": "OMNI_B", "clanTag": "OMNI"},
            ],
        }
        t_res = bot.resolve_render_embed_data(
            header=t_header,
            stderr_text="TEAM_ALPHA: [RAIN]\nTEAM_BRAVO: [OMNI]\nWINNING_TEAM: [RAIN]\nMATCH_RESULT: Victory\n",
            is_dual=False,
            mode_name="Tournament Domination",
            map_name="Northern Lights",
            ship_name="Marceau",
        )
        self.assertEqual(t_res["embed_title"], "[RAIN] vs. [OMNI]")
        self.assertIn("**Tournament Domination:** Northern Lights", t_res["info_line"])
        self.assertIn("**Victory:** [RAIN]", t_res["info_line"])

    def test_classify_renderer_error_categorizes_version_and_vfs_markers(self):
        title, color, msg = bot.classify_renderer_error(
            "Error: EXTRACTED_VFS_MISSING: VFS directory / CAS dump not found: /data/15.11.0", 1
        )
        self.assertEqual(title, "Game Data Error")
        self.assertEqual(color, 0xE74C3C)
        self.assertIn("EXTRACTED_VFS_MISSING", msg)
        self.assertIn("CAS dump not found", msg)

        title, color, msg = bot.classify_renderer_error(
            "Error: GAME_PARAMS_FAILED: Failed to parse content/GameParams.data", 1
        )
        self.assertEqual(title, "Game Data Error")
        self.assertIn("GAME_PARAMS_FAILED", msg)

        title, color, msg = bot.classify_renderer_error(
            "Error: REPLAY_VERSION_NEWER: Replay build 13699633 is newer.", 1
        )
        self.assertEqual(title, "Unsupported Version")
        self.assertEqual(color, 0xE67E22)
        self.assertEqual(msg, "Replay build 13699633 is newer.")

        title, _, msg = bot.classify_renderer_error("ArenaIdMismatch", 1)
        self.assertEqual(title, "Render Failed")
        self.assertIn("Arena ID mismatch", msg)

        title, _, msg = bot.classify_renderer_error("unknown error", 2)
        self.assertEqual(title, "Render Failed")
        self.assertIn("exited with code 2", msg)


if __name__ == "__main__":
    unittest.main()
