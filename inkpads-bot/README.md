# InkPads Minimap Renderer Discord Bot

A Discord bot to receive `.wowsreplay` files from users, and return high-quality single or dual-render video outputs utilizing the renderer and analysis engine.

## Features
- **`/render`**: Upload a `.wowsreplay` file to generate a tactical MP4 minimap video.
- **`/ping`**: Check bot responsiveness and gateway latency.
- **`/invite`**: Get an ephemeral invite link to add the bot to another Discord server (optional).
- **Dual-Replay Sync**: Upload an opposing team replay from the same match to eliminate fog of war and generate a synchronized view.
- **Customizable**: Toggle ship movement trails and detection/weapon ranges.
- **CPU/GPU Modes**: Hardware encoding by default, with software CPU encoding (`FORCE_CPU=true`) for VPS hosts without a GPU.
- **Clan Battles Bridge (Optional)**: Non-blocking background forwarding of official Clan Battle replays from `/render` to InkPads.

## Bot Module Layout
- `bot.py`: Discord bot entrypoint, `/render`, `/ping`, `/invite`, and render queue semaphore.
- `replay_meta.py`: Replay header parsing, WoWS build/version validation, formatting, and match classification.
- `media_utils.py`: Subprocess timeout enforcement, FFmpeg size fallback, and stale temp cleanup.
- `cb_bridge.py`: Optional non-blocking Clan Battles preflight + upload bridge.
- `legacy_kots.py`: Isolated `LegacyKotsCog` for `wows-tournaments.com` render payloads (disabled by default).
- `analyzer.py`: Replay telemetry/clan-tag extraction via `replayshark`.

## Setup Instructions

### 1. Requirements
- **Python 3.9+**
- **FFmpeg** (Must be in your system PATH/installed via package manager on VPS)
- **World of Warships** installation or pre-extracted game data (`WOWS_EXTRACTED_DIR`)

### 2. Configuration
1. Copy `.env.example` to `.env`.
2. Edit `.env` and configure the following variables:
   - **`DISCORD_TOKEN`**: Your Discord bot token.
   - **`WOWS_PATH`**: Path to the World of Warships directory (for local rendering using the game assets).
   - **`WOWS_EXTRACTED_DIR`**: Optional. Path to the pre-extracted game asset directory. Useful for VPS environments with storage constraints to avoid mounting the full game directory.
   - **`RENDERER_PATH`**: Optional. Explicit path to the `minimap_renderer` binary if not placed in the default locations.
   - **`RENDERER_FONT_PATH`**: Optional. Path to a custom `.ttf` font file to override the primary font face (e.g. `WarHeliosCondCBold.ttf`).
   - **`FORCE_CPU`**: Optional. Set to `true` to force software CPU encoding instead of GPU encoding. Essential for VPS hosts that lack a dedicated GPU. Note: Enabling this will automatically hide/disable the `cpu_mode` option in the `/render` slash command, as CPU encoding is forced globally.
   - **`RENDERER_CODEC`**: Optional. Override the video encoder codec (options: `h264`, `h265`, `av1`). Defaults to `h264` when `FORCE_CPU` is enabled, and `h265` otherwise.
   - **`MAX_CONCURRENT_RENDERS`**: Optional. Maximum parallel render jobs (defaults to `1`).
   - **`RENDERER_TIMEOUT_SEC`** / **`FFMPEG_TIMEOUT_SEC`**: Optional. Subprocess timeouts in seconds (defaults: `600` and `180`).
   - **`ENABLE_INKPADS_LAYOUT`**: Optional. Set to `true` to enable extended layout preset options (e.g. `C: InkPads`) in `/render` command choices. Defaults to `false`.
   - **`ENABLE_INVITE_COMMAND`**: Optional. Set to `false` to disable the `/invite` slash command. Defaults to `true`.
   - **`BOT_INVITE_URL`**: Optional. Override the auto-generated OAuth2 invite URL returned by `/invite`.
   - **`DEV_GUILD_IDS`**: Optional. Comma-separated guild IDs for immediate guild-scoped command sync during development (skips global sync).
   - **`ENABLE_CB_BRIDGE`**: Optional. Set to `true` to enable the non-blocking Clan Battles `/render` bridge to InkPads. Defaults to `false`.
   - **`INKPADS_BRIDGE_URL`**: Base URL of the InkPads backend (e.g. `https://inkpads.pages.dev`). Required when `ENABLE_CB_BRIDGE=true`.
   - **`INKPADS_BRIDGE_SECRET`**: Shared secret sent as `X-Bridge-Secret`. Required when `ENABLE_CB_BRIDGE=true`.
   - **`CB_BRIDGE_TIMEOUT_SEC`**: Optional. Request timeout in seconds for the CB bridge (defaults to `10.0`).
   - **`TOURNAMENT_LISTEN_CHANNEL_ID`**: Optional. Discord Channel ID(s) (comma-separated) where `wows-tournaments.com` posts match render request payloads. Leaving this unset keeps the legacy tournament listener and privileged `message_content` intent disabled.
   - **`TOURNAMENT_ALLOWED_HOSTS`**: Optional. Comma-separated domain allowlist for tournament replay and callback URLs (SSRF protection).

## Clan Battles Bridge (Optional)

When `ENABLE_CB_BRIDGE=true` (with `INKPADS_BRIDGE_URL` and `INKPADS_BRIDGE_SECRET` configured), `/render` performs a background, best-effort handoff for official Clan Battles only:

1. **Runs after Discord upload**: The `/render` video and embed are posted to Discord first; the bridge runs asynchronously in a background task so it never blocks the user or render queue.
2. **Local filtering**: Non-Clan Battles (Randoms, Ranked, Co-op, Brawl, Operations, Training Rooms, intra-clan scrims, and tournaments) are dropped locally with zero network requests.
3. **Header preflight**: Sends lightweight header metadata to `POST /api/worker/batch-preflight`. Duplicates, unresolved draws/incomplete matches, and prior-season replays are skipped without uploading the `.wowsreplay`.
4. **Graceful failure**: Timeouts or InkPads HTTP errors are logged and ignored cleanly—Discord `/render` behavior is unaffected.

## WoWs-Tournaments Integration Workflow (Dormant Unless Configured)

The bot includes an isolated cog (`LegacyKotsCog` in `legacy_kots.py`) for `wows-tournaments.com` automated match replay render requests. It is **not loaded** and does **not** request the `message_content` intent unless `TOURNAMENT_LISTEN_CHANNEL_ID` (or `ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER=true`) is set.

### Architecture Overview

```
 ┌──────────────────────┐          ┌──────────────────────┐          ┌──────────────────────┐
 │ wows-tournaments.com │ ───────> │  Hidden Discord Ch.  │ ───────> │  InkPads Render Bot  │
 └──────────────────────┘          └──────────────────────┘          └──────────┬───────────┘
            ▲                                                                   │
            │                         HTTP Callback                             │ Post Video
            └───────────────────────────────────────────────────────────────────┤ to Target Channel
                                     { messageId, channelId }                   ▼
                                                                     ┌──────────────────────┐
                                                                     │ Public Discord Ch.   │
                                                                     └──────────────────────┘
```

### 1. Payload Format
The website posts a JSON payload (either formatted raw, enclosed in backticks, or uploaded as a `.json` file attachment) into the configured `TOURNAMENT_LISTEN_CHANNEL_ID`:

```json
{
  "callbackUrl": "https://wows-tournaments.com/api/matches/set-render-message?secret=<SECRET>",
  "targetChannelId": "1095389535510208512",
  "replays": [
    {
      "tag": "TA",
      "replay": "https://wows-tournaments.com/api/matches/report/replay?id=7"
    },
    {
      "tag": "TB",
      "replay": "https://wows-tournaments.com/api/matches/report/replay?id=8"
    }
  ]
}
```

### 2. Processing Pipeline
1. **Listener & Ingestion**: `LegacyKotsCog` in `legacy_kots.py` filters messages targeting `TOURNAMENT_LISTEN_CHANNEL_ID`, cleans formatting wrappers, and extracts the payload.
2. **Replay Acquisition**: Downloads primary (`TA` / Green) and secondary (`TB` / Red) team replays asynchronously to temporary workspace storage.
3. **Rendering**: Invokes the `minimap_renderer` CLI binary with dual-replay flags (`--red-replay`) to produce a unified match MP4 video.
4. **Discord Publication**: Uploads the resulting MP4 video along with match metadata (map, game mode, date/time, opponent clan) to `targetChannelId`.
5. **Callback Acknowledgment**: Performs an HTTP `POST` request to `callbackUrl` passing `messageId` and `channelId` (and `guildId` if available) as URL query parameters, as well as in the JSON payload body (with automatic fallback to `GET` if the endpoint returns HTTP 405):
   - **Query Parameters**: `?messageId=<DISCORD_MESSAGE_ID>&channelId=<TARGET_CHANNEL_ID>&guildId=<GUILD_ID>`
   - **JSON Body**:
     ```json
     {
       "messageId": "<DISCORD_MESSAGE_ID>",
       "channelId": "<TARGET_CHANNEL_ID>",
       "guildId": "<GUILD_ID>",
       "messageUrl": "https://discord.com/channels/<GUILD_ID>/<TARGET_CHANNEL_ID>/<DISCORD_MESSAGE_ID>"
     }
     ```

### 3. Installation & Run

#### On Windows (Local Dev):
1. Run `setup_bot.bat` from the root directory to initialize the environment and install dependencies.
2. Build the renderer:
   ```cmd
   build_renderer.bat
   ```
3. Run the bot:
   ```cmd
   python inkpads-bot/bot.py
   ```

#### On Linux (VPS Deployment):
1. Initialize the setup script:
   ```bash
   chmod +x setup_bot.sh
   ./setup_bot.sh
   ```
2. Build the renderer:
   ```bash
   chmod +x build_renderer.sh
   ./build_renderer.sh
   ```
3. Run the bot:
   ```bash
   python3 inkpads-bot/bot.py
   ```

### 4. Updating the Bot & Renderer (VPS/Linux)
To update the repository, rebuild the renderer (which will automatically compile and copy the new binary to the bot directory), and restart the bot service:
1. Pull the latest changes:
   ```bash
   git pull
   ```
2. Build the renderer:
   ```bash
   ./build_renderer.sh
   ```
3. Restart the systemd service:
   ```bash
   sudo systemctl restart inkpads-bot.service
   ```

### 5. Docker Deployment
As an alternative to systemd, the repository includes a multi-stage `Dockerfile` and `docker-compose.yml` for automated deployment:
1. Ensure Docker and Docker Compose are installed on the host.
2. Build and launch the bot container:
   ```bash
   docker compose up -d --build
   ```

### 6. Running as a Daemon (systemd on VPS)

To keep the bot running persistently on a Linux VPS, use the provided `inkpads-bot.service` template:
1. Copy the service template to the systemd folder:
   ```bash
   sudo cp inkpads-bot/inkpads-bot.service /etc/systemd/system/inkpads-bot.service
   ```
2. Edit `/etc/systemd/system/inkpads-bot.service` to update the paths, user, and group for your VPS.
3. Reload systemd, enable, and start the service:
   ```bash
   sudo systemctl daemon-reload
   sudo systemctl enable inkpads-bot.service
   sudo systemctl start inkpads-bot.service
   ```
4. Monitor logs with:
   ```bash
   journalctl -u inkpads-bot.service -f
   ```

### 7. Asset Extraction & File Path Case Sensitivity (Linux VPS Note)
When deploying pre-extracted game asset directories (`WOWS_EXTRACTED_DIR`) on Linux hosts with case-sensitive filesystems (e.g., ext4, xfs):
- Ensure that extracted asset directory trees maintain standard Wargaming internal casing (e.g., `gui/dogTags/` or `gui/dogtags/`).
- Player dog tag and emblem assets (`DT_Default.png`) are automatically looked up across standard path variants (`gui/dogTags/`, `gui/dog_tags/`, `gui/dogtags/`). If player emblems or dog tags fail to resolve on a Linux host, verify that the extraction tool did not alter folder or filename casing during extraction.

### 8. Validating Extracted Data & `game_params.rkyv` Compatibility
When using a custom export script (instead of `wows-data-mgr dump-renderer-data`) to populate `WOWS_EXTRACTED_DIR`:
- Both CAS-format dumps (`metadata.toml` + shared `common/` store) and legacy `vfs/` dumps are supported.
- Every build directory must include `scripts/entities.xml`, `scripts/entity_defs/`, and `content/GameParams.data` (in CAS or `vfs/`), along with `constants.json` and `translations/en/LC_MESSAGES/global.mo` if available.
- If `game_params.rkyv` is missing or was written with an older cache format version after a renderer upgrade, `minimap_renderer` automatically falls back to parsing `content/GameParams.data` from the VFS (caching the rebuilt `.rkyv` in a writable temp override directory if the mount is read-only).
- Run a preflight check across all builds before deploying or swapping extracted data:
  ```bash
  ./target/release/minimap_renderer --verify-extracted --extracted-dir ./game_data/extracted
  ```
  Pass `--recreate-game-params` alongside `--verify-extracted` to also rebuild any missing or stale `game_params.rkyv` caches in place.

## How to use in Discord
Once the bot is running and invited to your server:
1. Type `/render`.
2. Attach your `.wowsreplay` file.
3. (Optional) Attach a second replay for dual-view.
4. Set options like `show_trails` to `True` if desired.
