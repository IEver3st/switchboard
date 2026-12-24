# Switchboard Rust Architecture & Runtime Inventory

Detailed reference notes moved out of `AGENTS.md`. Keep this file synced when adding crates, polling loops, or encoder workarounds.

## Crate layout

| Crate | Owns |
| --- | --- |
| `crates/capture` | WGC capture (display or one app window), HDR tone mapping, D3D11 NV12 conversion, MF and AMF encoders (H.264, HEVC, AV1), WASAPI tracks, disk ring, MP4 muxer, cursor track |
| `crates/app` | `switchboard-rs.exe`: service, tray, hotkey, notices, window (CPU-rendered egui), updater, migration, FFmpeg provisioning, diagnostics |
| `crates/media` | Editor playback, frames and waveforms (runs in `--media-host`) |
| `crates/project` | Clip edits and montages |
| `crates/export` | FFmpeg export for sharing |
| `crates/autocapture` | Game event detection and reaction clipping |
| `crates/log` | Rotating per-role logs and crash reports |

One executable, five roles:

- `--background` (default): service. Owns settings (`%LOCALAPPDATA%\Switchboard Native\settings.json`), capture engine, tray, hotkey and notices. Single instance via `Local\SwitchboardNative` mutex.
- `--ui`: window. Started on demand, exits when closed, talks to service over a per-user named pipe (JSON lines, `protocol.rs`). Renders `ServiceState` snapshots and sends requests; captured frames and audio never cross the pipe.
- `--media-host`: editor decoding, kept out of the window process.
- `--voice <phrase> <microphone>`: listens for the save phrase (see Speech and sound).
- `--mcp`: MCP server on stdin and stdout, started by the user's AI app and ended when that app closes stdin (see MCP server).

## Logs and diagnostics

- Logs: `%LOCALAPPDATA%\Switchboard Native\Logs\{service,ui,media,voice,mcp}.log` (rotated) plus `crash-<role>-<time>.txt`.
- `diagnostics::report` (Settings > Diagnostics > Copy diagnostics; Settings > General > Report a problem) collects versions, encoder/codec, frames, track errors, settings, crash reports and log tails with user profile and name redacted.

## Encoders and HDR

- On AMD adapters, direct AMF (`amfrt64.dll`) is tried first because AMD's Media Foundation encoders cap out below 120 fps at 1440p and can accept frames without emitting output; MF is tried if AMF cannot start. On non-AMD adapters, MF hardware encoders are tried first with event-driven `BeginGetEvent` pumping. If an MF encoder on AMD stays silent for 1 s, the pipeline switches to AMF on the same adapter. A codec producing zero frames (without GPU reset) is remembered per adapter for the session and falls back to H.264 with a note in Settings.
- AMF wraps FIFO-cycled NV12 textures (`RENDER_TARGET | SHADER_RESOURCE`, flushed after `VideoProcessorBlt`) with an `AMFSurfaceObserver` so textures return to the pool only when AMF releases the surface.
- An AMF or AMD MF encoder that errored, lost its device, stalled, or held frames over 1 s without output is **never** terminated: AMD's `Terminate`/MFT shutdown on a broken encoder can hang or crash in `amdxx64.dll` (seen 2026-11-08). Abandon it to the driver (~100 MB VRAM and 850 handles each) and log the abandonment. After 2 abandoned encoders (shared across AMF and AMD MF), or a device-removed/reset error after an earlier abandon, the service restarts itself in a fresh process (up to 3 times in 10 min with 10/30/60 s backoff); if exhausted, retries stop the Replay popover offers Restart Switchboard. `DXGI_ERROR_UNSUPPORTED` (seen while an AMD driver update was installing, 2026-12-22) and `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE` from device creation count as a lost device, so an earlier abandoned encoder leads to a fresh process instead of endless retries.
- HEVC and AV1 use 0.7x H.264 bitrate. Sharing re-encodes them to H.264 because stream-copy is H.264 only, using `-hwaccel d3d11va -c:v av1` for AV1 inputs when hardware export is available (software fallback on failure).
- Editor hardware decoding (`crates/media`) only omits `MF_MT_FRAME_SIZE` for H.264 (avoiding Microsoft's H.264 MFT CPU frame pool) and falls back to the unstripped type; AV1 and HEVC keep `MF_MT_FRAME_SIZE` because Microsoft's AV1 Video Extension MFT rejects input types without it.
- HDR displays: WGC delivers FP16 scRGB, which `tonemap.rs` maps to SDR using the display's SDR white level (verified on a forced path only; no HDR display tested).

## Editor preview

- `preview_surface.rs`: the window owns a DirectComposition visual over its own HWND and hands the surface handle to `--media-host`, which presents decoded frames into it from the GPU (`media/surface.rs`). No picture crosses process memory, so playback speed does not depend on preview size. The window only moves, clips and shows or hides the visual.
- Blur, text, captions, picture adjustments and vertical framing are composed on the GPU in the same step (`media/scene.rs`, Direct2D effects on the decoder's device). `app/scene.rs` turns a project into that scene. Its geometry follows `crates/export`'s FFmpeg graph, so change both together.
- The surface is hidden and frames are drawn by the window (shared memory, `media_host::frames`) while a menu or dialog covers the preview, while an overlay is being dragged, or when a composition surface could not be created.
- `media/player.rs` keeps 3 frames ahead, waits for each frame's time on a high-resolution timer, and rebuilds the decoder after a device loss (at most 5 times in 30 s).
- Waveforms read AAC packets straight from the MP4 index and decode them on several below-normal threads (`media/aac.rs`). Files that path can't read use the Media Foundation source reader. Closing the editor cancels the work.

## Export

- Montage segments are rendered to `.mov` with PCM audio and the sound is encoded to AAC once, in the final step. Encoding each segment to AAC added about 30 ms of audio delay per cut. `alimiter` runs with `latency=1` so its look-ahead adds none either.

## Saved files

- The library, settings, projects and the clip index are written to a temporary file, flushed and renamed (`project/files.rs`), and reads retry for half a second while another process holds them. A damaged file is copied to `<name>.invalid-<time>.json`, everything readable in it is kept, and the repaired version is saved. A clip named only in a damaged project list still counts as in use, so it is never deleted as unused.

## Window

- `App::shortcuts` handles keys on Clips and Settings only and `App::editor_keys` handles them in the editor. Both stand down while a dialog or menu is open, or a text field had focus on the last pass, because egui drops focus before either runs when Esc is pressed.
- Chinese, Japanese and Korean names use the Windows fonts, mapped read-only from disk so they add no private memory (`theme.rs`). Right-to-left text is not shaped.

## Session recording

- `capture/session.rs` copies encoded packets out of the disk ring, so a session adds nothing to the capture callbacks and, at the default Same as replay setting, no second encoder. If replay is off, the service starts the engine for the session alone and stops it when the session ends.
- While recording, a part is `<name>.session-writing` (media) plus `.session-index` (packet index and moments). Stopping writes the MP4 index into the media file and renames it, so a long session is never copied. Settings changes that alter the video format, and 3.9 GB on FAT volumes, close the part and start the next one.
- Leftovers are finished on the next start (`session::recover`), and half-written cuts are removed. Folders that held a session are kept in `session-folders.json`, so changing the clips folder does not orphan one. Files another process holds open are left alone. An index that can't be read is renamed to `.session-unreadable` and reported once; its media stays next to it. If power was lost after the media was named but before the index was removed, the finished MP4 is added to the library as usual.
- An engine restart keeps the session open and resumes from the oldest keyframe in the new ring. A gap over 1 s is closed up instead of recorded as a frozen picture, and moments keep their place.
- Recording stops itself, and finishes the file, when free space falls below 2 GB. It will not start below 3 GB.
- With Sessions > Video on Smaller (1080p, 60 fps, High) while replay runs at a higher setting, the service runs a second engine for the session (`session_engine`). Turning replay on or off mid-session moves the running engine between the two roles instead of restarting it. If a second encoder can't start or fails, the session uses the replay's video; if the replay's engine fails, the session keeps recording on its own.
- Auto-record: a `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` hook, installed only while the list has apps, starts a session when a listed app comes to the front. It ends 12 s (`RECORD_APP_GONE`) after the app's last window closes. A session stopped by hand, or by a problem, stays stopped until that app closes.
- `trim_sessions` runs after a session is saved. Over the limit, it deletes the oldest sessions first and never a favorite, one a project uses, the newest, or anything that isn't a session. It is skipped when the project list can't be read, and a session open in the editor or being cut can't be deleted.
- Delete session, keep moments: the service cuts the moments and every part a montage uses, the window points the montages at the new clips, and only then is the session deleted. Any failure leaves the session in place.
- `session::cut` makes clips from a session without re-encoding, starting at the keyframe at or before the cut. Files with reordered frames (`ctts`) are refused.

## Speech and sound

- Nothing leaves the PC. `packs.rs` downloads pinned models on first use into `%LOCALAPPDATA%\Switchboard Native\Speech` and checks size and SHA-256: YAMNet (7.5 MB, Find moments), whisper.cpp with the small model and Silero VAD (199 MB, captions). Uninstall removes them.
- Find moments (`listen.rs`): `media/speech.rs` decodes voices to 16 kHz mono and `media/sound_events.rs` runs YAMNet in plain Rust. It ranks laughing, shouting, several people talking and loud parts. Without the model it falls back to loudness.
- Captions (`transcribe.rs`): one `whisper-cli` run per voice track at below-normal priority, in a job object tied to the window, so closing the window or cancelling ends it. Work files live in the Speech folder, and leftovers are removed when the window next opens.
- Save by voice (`voice.rs`): the service runs `switchboard --voice <phrase> <microphone>` while an engine runs and the setting is on. That helper opens its own 16 kHz microphone stream and feeds sherpa-onnx's 3.3M-parameter keyword model, one CPU thread, about 9% of a core while someone talks and 50 MB of memory. It prints `heard`, `listening` or `problem …` lines; the service saves the clip. It skips decoding after 2 s of silence. The helper keeps the model and its DLLs out of the recorder, so stopping is a process kill and a crash there can't end a recording. The model and runtime (25 MB) download on first use into the Speech folder. Phrases are spelled with the model's own word pieces, so only English works. Each phrase is given to the model in its eight likeliest spellings, with twelve search paths. Two streams of the same audio run 160 ms apart (`SECOND_LISTENER_LAG`), because the model reads 320 ms blocks and misses phrases that fall badly across them; either one can trigger. A single word uses stricter limits (`ONE_WORD`), since a word like "clip" otherwise fires on "click" and "flip" about once a minute. The helper levels the microphone first (`Ears::level`, up to 20x), because the model misses quiet speech. Windows' SAPI recognizer was dropped: next to dictation it missed real speech, and alone it fired 25 times in 10 minutes of game talk.
- Vertical clips (`ui/vertical.rs`): one background job in the window exports each picked moment at up to 1080x1920 and about 24 Mbps. Closing the window cancels it.

## FFmpeg provisioning

Recording, saving and editing never use FFmpeg. Sharing locates it in order: `SWITCHBOARD_FFMPEG`/`SWITCHBOARD_FFPROBE`, next to the exe, `PATH`, `%LOCALAPPDATA%\Switchboard Native\FFmpeg\<PINNED_FFMPEG>`, then the 0.9 install. If missing, the service downloads the pinned build once on start (`ffmpeg_setup::ensure`, one thread, no polling) and publishes progress via `ServiceState.ffmpeg`; the share dialog waits and sends `InstallFfmpeg` once to retry. `ffmpeg_setup.rs` verifies size and SHA-256 before unpacking. The executable links CRT statically (`switchboard-rs/.cargo/config.toml`). Bumping the version updates `PINNED_FFMPEG`, URLs, `SIZE` and `SHA256` together. Uninstall removes the provisioned copy.

## MCP server

- `mcp/mod.rs` speaks JSON-RPC lines over stdio. It serves revision 2026-07-28 (no handshake, version in `_meta`, `server/discover`) and the `initialize` revisions back to 2024-11-05. Each tool call runs on its own thread, reports progress when asked, and stops on `notifications/cancelled`.
- `mcp/live.rs` opens the service pipe for one call only. A connected client makes the service publish its state every second, so an idle AI app must not hold a connection.
- `mcp/shelf.rs` reads the library directly. Every change to clips, settings or recording goes through the service, except deletion, which moves files to the Recycle Bin. Clip names are checked against the clips folder, so a tool can't reach other files.
- `mcp/render.rs` runs exports, captions and Find moments one at a time (`ONE_HEAVY_JOB`), with the same code as the window.
- `mcp/schema.rs` is the only list of tools and options; `tools::call` rejects options that aren't in it.
- The process keeps its exe locked while an AI app is open. `update.rs` therefore moves the old exe to a free `.old` name instead of assuming the last one can be deleted.

## Save glow

`glow.rs` draws a soft light at the top of the recorded display after the service confirms a manual clip, a session, or an Auto Capture clip whose notice is on. It is a layered, click-through window on the tray thread, excluded from capture; if Windows can't exclude it, it isn't shown. It repaints about 1.8 s per save and holds no bitmap or timer afterwards. Exclusive fullscreen games cover it.

## Polling inventory

| Where | Interval | Why | Stops when |
| --- | --- | --- | --- |
| `app/service.rs` tick | 1 s | Status for open window | Window disconnects |
| `app/service.rs` tick | 1 s (`APP_FOLLOW_INTERVAL`) | Retarget Game loopback to followed app | Not in app mode |
| `app/service.rs` tick | 5 s | Engine health, video lag (`VIDEO_LAG_LIMIT` 12 s), auto-recorded app still open | No engine, retry, Auto Capture or auto-recorded app |
| `app/service.rs` | 5 s (`CHAT_APP_CHECK`) | Chat app started or quit after replay began | Engine stops or Chat follows a device |
| `app/service.rs` | 5 s (`RETRY_AFTER`), 10 s after GPU reset | Restart failed engine | Engine starts, replay off, or process recovery |
| `app/service.rs` | 10 / 30 / 60 s (`RECOVERY_DELAYS`) | Restart service after AMD encoder abandonment (max 3/10 min) | Restart, replay off, or budget exhausted |
| `app/service.rs` | 3 s / 30 s | Start after resume or missed resume event | Engine started |
| `app/update.rs` | 15 s, then hourly | Update check | Updates turned off |
| `app/auto.rs` | 2 s (`GAME_CHECK`) | Game detection for Auto Capture | Auto Capture off |
| `app/auto.rs` | 100 ms (`MIC_PUMP`) | Reaction clipping mic levels | Reaction clipping off |
| `app/media_host.rs` | 33 ms, 16 ms while framing moves or the preview is zoomed in (`STATUS_INTERVAL`, `FAST_STATUS_INTERVAL`) | Playback position to window | Playback pauses |
| `app/media_host.rs` | 10 ms | Freeze frames and segment ends | Playback pauses |
| `app/media_client.rs` | 3 s (`LINGER`) | Keep media host warm between clips | Linger expires |
| `app/voice.rs` helper | 10 s (`MIC_RETRY`) | Reopen a microphone that is missing or failed | Microphone opens, setting off or no engine |
| `app/voice.rs` | 10 s doubling to 10 min (`FIRST_RETRY`, `LAST_RETRY`) | Restart voice recognition after a failed download or a crash | Helper runs, setting off or no engine |
| `app/glow.rs` | 15 ms (`FRAME_MS`) | Fade the save glow | 1.8 s after the save |
| `app/mcp/live.rs` | 200 ms (`CANCEL_CHECK`) | Cancel check while waiting for the service | Tool call ends |
| `app/transcribe.rs` | 100 ms | Caption progress and cancel | Transcription ends |
| `app/ui/vertical.rs` | 100 ms | Cancel check between export progress messages | Export ends |
| `app/ui/library.rs` | 10 s (`MISSING_RETRY`) | Re-check clips whose files were missing | Window closes |
| `app/ui/sources.rs` | 2 s | Open app windows for source menu | Menu closes |
| `autocapture/war_thunder` | 750 ms | Game's local HTTP telemetry | Game exits or Auto Capture off |
| `autocapture/http` | 100 ms slices | Abortable request wait | Request ends |
| `capture/video.rs` | 1 s (`APP_CHECK`) | Wait for chosen app to open | App window found |
| `capture/video.rs` | 2 to 30 s backoff | Retry failed window capture | Capture starts or engine stops |
| `capture/video.rs` | 2 to 60 s backoff | Reopen quiet display capture | Frames return or engine stops |
| `capture/video.rs` | 4 s stall, 1 s silent encoder | Detect frozen capture or silent MF encoder | Engine stops |
| `capture/wgc.rs` | 2 s on frame arrival | Display HDR state change | Capture stops |
| `capture/session.rs` | 500 ms (`COPY_INTERVAL`) | Copy new packets from the ring to the session file | Session ends |
| `capture/session.rs` | 5 s (`DISK_CHECK`) | Free space on the clips drive | Session ends |
| `capture/cursor.rs` | 120 Hz, 1 s heartbeat | Cursor track samples | Cursor track off or engine stops |
| `capture/audio.rs` | 200 ms (`IDLE_MS`) | Keep silent tracks on timeline | Engine stops |
| `capture/audio.rs` | per packet | Track levels for window | 2 s without reader |
