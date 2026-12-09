"""Subprocess execution, FFmpeg recompression, and temp cleanup helpers."""

import asyncio
import logging
import time
from pathlib import Path
from typing import Callable, Optional

logger = logging.getLogger("InkpadsBot")


def cleanup_stale_temp_files(temp_dir: Path, max_age_sec: int = 86400) -> int:
    """Remove orphaned temp files older than max_age_sec on startup."""
    removed = 0
    cutoff = time.time() - max_age_sec
    try:
        for p in temp_dir.iterdir():
            if p.is_file():
                try:
                    if p.stat().st_mtime < cutoff:
                        p.unlink()
                        removed += 1
                except Exception:
                    pass
    except Exception:
        pass
    return removed


async def run_subprocess_with_timeout(
    cmd: list[str],
    timeout_sec: int,
    session_id: str,
    label: str,
    create_subprocess_exec: Optional[Callable] = None,
) -> tuple[int, bytes, bytes]:
    """Run an async subprocess with a hard timeout, killing it cleanly if it hangs."""
    exec_fn = create_subprocess_exec or asyncio.create_subprocess_exec
    proc = await exec_fn(
        *cmd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
    )
    try:
        stdout, stderr = await asyncio.wait_for(proc.communicate(), timeout=timeout_sec)
        return proc.returncode or 0, stdout or b"", stderr or b""
    except asyncio.TimeoutError:
        logger.error(f"[{session_id}] {label} timed out after {timeout_sec}s; terminating process.")
        try:
            proc.kill()
        except ProcessLookupError:
            pass
        await proc.wait()
        raise TimeoutError(f"{label} timed out after {timeout_sec}s")


async def recompress_video_if_needed(
    output_path: Path,
    session_id: str,
    guild_limit_bytes: int,
    *,
    temp_dir: Path,
    ffmpeg_timeout_sec: int = 180,
    create_subprocess_exec: Optional[Callable] = None,
) -> Path:
    """Recompress output_path with ffmpeg if it exceeds 98% of the guild upload limit."""
    if not output_path.exists() or output_path.stat().st_size <= int(guild_limit_bytes * 0.98):
        return output_path

    logger.info(
        f"[{session_id}] Output size {output_path.stat().st_size} exceeds guild limit threshold "
        f"{int(guild_limit_bytes * 0.98)}. Compressing with ffmpeg..."
    )
    compressed_path = temp_dir / f"{session_id}_compressed.mp4"
    c_proc = None
    exec_fn = create_subprocess_exec or asyncio.create_subprocess_exec
    try:
        c_proc = await exec_fn(
            "ffmpeg", "-y", "-i", str(output_path),
            "-vcodec", "libx264", "-crf", "22", "-preset", "fast",
            str(compressed_path),
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.PIPE,
        )
        _, c_stderr = await asyncio.wait_for(c_proc.communicate(), timeout=ffmpeg_timeout_sec)
        if c_proc.returncode == 0 and compressed_path.exists() and compressed_path.stat().st_size > 0:
            output_path.unlink()
            return compressed_path
        logger.warning(
            f"[{session_id}] ffmpeg exited with code {c_proc.returncode}: "
            f"{(c_stderr or b'').decode('utf-8', errors='ignore')[:300]}"
        )
    except asyncio.TimeoutError:
        logger.warning(f"[{session_id}] ffmpeg recompression timed out after {ffmpeg_timeout_sec}s.")
        if c_proc:
            try:
                c_proc.kill()
            except ProcessLookupError:
                pass
            await c_proc.wait()
    except FileNotFoundError:
        logger.warning(f"[{session_id}] ffmpeg not found on system PATH; skipping secondary recompression.")
    except Exception as ff_err:
        logger.warning(f"[{session_id}] ffmpeg recompression failed: {ff_err}")

    if compressed_path.exists():
        try:
            compressed_path.unlink()
        except Exception:
            pass
    return output_path
