# Changelog

All notable changes to the Strom GStreamer Flow Engine project.

## [Unreleased]

### Added
- Audio Mixer: a voice isolation switch on each channel, between the HPF and the gate, that keeps speech and suppresses music, fans and other background sound (`chN_voice_isolation`, with `chN_voice_isolation_limit` for the most it may cut, in dB). Off by default; while on, the channel is mono and 60 ms late. On a mixer that does not run at 48 kHz every channel is now resampled to 48 kHz and back, also with the switch off. A default build downloads the 10.6 MB model with `curl`, see [DEVELOPMENT.md](DEVELOPMENT.md). Additive: two block properties per channel; no REST or event change (#1036)
- MPEG-TS/SRT Input: an `encoded_audio_codec` property for the `encoded_audio_outputs`. `as_arrived`, the default, changes nothing. With `aac`, `audio_enc_out_k` is always AAC-LC 48 kHz: a stream that already is one passes unchanged, any other is encoded at 128 kbit/s. Known limitation: HE-AAC with a 48 kHz core (96 kHz output) reads as AAC-LC 48 kHz in ADTS and passes unchanged. Additive: one block property; no REST, schema or event change (#2033)
- MPEG-TS/SRT Input: an `encoded_audio_outputs` property, off by default, that with `decode` on adds an output `audio_enc_out_k` beside each `audio_out_k`, carrying the same audio stream as it arrived, so a consumer that takes encoded sound need not encode it again. With it off, nothing changes. Additive: one block property and its pads; no REST, schema or event change (#1877)
- `STROM_GL_TO_VA=on` hands GL video (a GPU Vision Mixer's output) to VA-API and Quick Sync encoders as DMABuf through `vapostproc`, with no copy through system memory. Off by default; needs GStreamer 1.24 or later. With it off, nothing changes (#1889)
- Replay, offline export: with `layout_changes` on, a video transition between clips of different picture sizes blends instead of cutting. The output keeps the outgoing clip's size until the transition ends, with the incoming picture scaled into it and black borders (#1767)
- Replay, real time: with `layout_changes` on, a video transition into a queued clip of another picture size blends instead of cutting, with the same size rules as the offline export (#1767)
- Replay: video transitions in real time. `cue_next` takes an optional `video_transition` and `video_fade_out`, `cue` a `video_fade_in` and `video_fade_out`, with the values and limits of the offline export, and `features` has `video_transitions`. Left out, the pictures are as before. Additive: new optional command fields (#1767)
- Page stingers: a stinger can play a web page from an HTML Input block in stinger mode, with the cut placed on a frame by the page's own timing. Additive: an optional `source_kind` on `StingerState` (#1056)
- Media Player, offline export: video transitions between `clips` items. An item takes an optional `video_transition` (`cut`, `mix`, `wipe`, `fade_in`, `fade_out`, `v_fade`), the first item a `video_fade_in` and the last a `video_fade_out`. System-memory frames are blended on the CPU, GL and CUDA frames in GL. Left out, the pictures are as before. Offline only. Additive: new schemas (#1767)
- Time-limited TURN credentials (TURN REST API, coturn `use-auth-secret`). With `STROM_TURN_AUTH_SECRET` (`[server] turn_auth_secret`) set, a TURN URL configured without user and password gets a minted credential, both from `GET /api/ice-servers` and in the flows Strom starts. Lifetimes: `STROM_TURN_CREDENTIAL_TTL` (`turn_credential_ttl_seconds`, 1 h) for API clients and `STROM_TURN_SERVER_CREDENTIAL_TTL` (`turn_server_credential_ttl_seconds`, 30 days) for Strom's pipelines. Without a secret nothing changes. Additive: no REST or schema change (#1256)
- Block health: a link that never formed, so that media cannot flow although every block reports healthy, now fails the block that owns its source and names the link (only its source where Strom inserted a tee).
- Media Player, offline export: audio transitions between `clips` items. An item takes an optional `transition` (`cut`, `mix`, `fade_in`, `fade_out`, `v_fade`, with duration, alignment, offset and curve), the first item a `fade_in_ms` and the last a `fade_out_ms`. Left out, the audio is as before. Offline only; real time follows (#1708). Additive: `clips` is a JSON string property, so no REST or schema change (#1709)
- Replay: `cue` and `cue_next` take an optional `audio_tracks`, the clip's own choice of audio tracks, used instead of the group's `audio` choice from the first sample of the clip, in `audio_out` and on every `audio_out_<k>`. Left out, nothing changes. An older Strom refuses the field, so clients check for the `clip_audio_tracks` replay feature. Additive: optional fields, no `api_version` change (#1710)
- WHIP Input: `WhipSessionStarted` and `WhipSessionEnded` events on `/api/ws`, one each per publisher session, with the flow, block, endpoint id, session id and slot. `WhipSessionEnded` carries a `reason`: `client_delete`, `ice_failed`, `idle_reaped`, `displaced`, `flow_stopped` or `error` (reserved, nothing sends it yet). Additive: no existing event changes (#1100).
- Media Player, Playlist mode: an `eos_at_end` property, off by default. With it on and `loop_playlist` off, every output gets end-of-stream after the last file has played, so a flow whose only source is the player ends (`PipelineEos`) and an offline TAMS Output reports its write. Nothing more plays on those outputs until the flow restarts. With it off, nothing changes. Additive: no REST, schema or event change (#1651)
- TAMS Output, offline mode: a `TamsWriteFinished` event when the write ends, `complete` once every segment is registered after end of stream (no stop needed), or `failed` with a reason. A flow stopped before end of stream sends neither, unless an upload fails during the stop. In offline mode a segment that cannot be uploaded after its retries now ends the write instead of being parked. With `retention_s` also set, retention now stops when the input ends, so what is in the store then stays there while the flow keeps running. Live mode is unchanged. Additive: one new WebSocket event (#1619)
- Recorder: a `compact_mp4` property, off by default, for the MP4 container. A recording that ends with end-of-stream (an offline export) is then written with no reserved header space and no robust muxing, and with the header ahead of the media data (`faststart`), so the file holds no large `free` box and can start playing from a URL. A recording that is killed before end-of-stream is not playable in this mode. With it off, nothing changes. With `max_size_time_secs` set it applies to each split file (#1626)
- Fault injection for containment checks, testing only: `POST /api/flows/{id}/debug/fault` posts an error from a named element of a running flow (`mode: "error"`), so a test can see that other flows go on. Off by default: the route answers 404 until the instance is started with `STROM_DEBUG_FAULT_INJECTION=true` (or `[debug] fault_injection = true`). It is under `/api`, so authentication applies. Never enable it in production. Additive: a new route and schema, no `api_version` change. See [FAULT_INJECTION.md](FAULT_INJECTION.md) (#1570)
- Strip Switcher: a `backend` property, `auto` (default), `cpu` or `gpu`. `auto` is `gpu` on a host that has the GL elements and hardware OpenGL (not a software renderer), otherwise `cpu`, and never fails the build; the choice is logged. With `gpu` the strip is composed by `glvideomixerelement` (a `glupload` and a `glcolorconvert` in front of each tile, a `gldownload` behind the mixer). The inputs, the selectors and the cut stay in system memory and the outputs are in system memory on both backends. `gpu` on a host without the GL elements fails the block's build; it does not fall back to `cpu` (#1333).
- Media Player, offline export: an item of `clips` takes an optional `source`, in the form of the player's `source` and in the same store (the same TAMS gateway with the block's auth, or a local directory), so one export can mix cameras. A clip without it plays from the player's source. The output rate and grid stay the player's. A clip source in another store, or one that does not open, refuses the flow when it is built; a picture size the output refuses (`layout_changes` off) fails the export when that clip starts. The feature string `clip_source` that announces this to clients, and a check of picture size and audio tracks before the first buffer, follow in a separate change. Additive: `clips` is a JSON string property, so no REST or schema change
- Media Player, offline export: before the first buffer each distinct clip source (the player's included) is decoded once at its clip's in point, and the whole export is refused with a flow error, with nothing written, when a clip's source has another picture size than the player's `source` (`layout_changes` off; on, the output sends new caps at the cut) or a clip's `audio_tracks` names a track its source lacks. `GET` replay features now list `clip_source`. Additive: one value in an existing string list, no schema change (#1529)
- WHIP Output (`whipsink`): a lost session is rebuilt in place, with backoff, for as long as the flow runs. A session counts as lost when ICE or the connection fails, when it never connects, or when the WHIP server sends no RTCP receiver report for `receiver_report_timeout` seconds (new block property, default 10, 0 turns that check off). The last case is a media server that restarts and keeps ICE up while it drops every packet, which no connection state shows. While there is no session the block drops its input, so upstream keeps flowing, and a key frame is requested from upstream when the new session connects. The flow never fails for a lost session and no new event is sent. Additive: no existing property or route changes. The other implementation (`whipclientsink`) is unchanged.
- WHEP Input (`whepclientsrc`) and WHIP Output (`whipclientsink`): a lost session is rebuilt in place, with backoff, for as long as the flow runs, as `whepsrc` and `whipsink` already do. The block exposes a stable bin under the same element id, with the session element inside it, and replaces that element when the session fails, never connects, or (WHIP Output) the server sends no RTCP receiver report for `receiver_report_timeout` seconds, which now applies to both WHIP Output implementations. While a WHIP Output session is down its inputs are dropped, so upstream keeps running. No new property, event or API; the lost session is not an error of the flow (#1358).
- WHIP Input: a guest whose audio stops while their video keeps arriving is now reported in block health as `whip_medium`, `audio` / `publisher_stopped`. The seat is not taken away.

### Fixed
- Media Player: an import from an MPEG-TS file with its PCR on the video PID and missing video frames keeps its timeline; before, `tsdemux` moved timestamps early behind each hole. It does so in a playlist with `eos_at_end` on and `loop_playlist` off. **Behaviour change** for such a player: it refuses a seek to anywhere but a file's start (the seek route answers 400 "Seek failed"), and it may report no duration for an MPEG-TS file. Other players are unchanged. No REST, schema or event change (#1727)
- Video Encoder: VA-API encoders that have `target-usage` now follow `quality_preset`, which they ignored before. **Behaviour change:** VA flows on the default preset (`ultrafast`), stored ones included, move from `target-usage` 4 to 7: faster, lower quality at the same bitrate. Set `quality_preset` to `medium` for the earlier value (#1903)
- Video Encoder: the Intel Quick Sync encoders now get `max-bitrate` at 1.2 times `bitrate`, as NVENC does, so VBR peaks are capped. Before, it was unset and complex pictures could run far above the target (#1902)
- Video Encoder: with `tune` at `zerolatency` (the default), the Intel Quick Sync encoders now run with `low-latency` on, so they no longer hold several frames. Any other `tune` turns it off. This lowers latency and GPU memory use, and also lowers the highest frame rate the encoder reaches at 4K (#1901)
- Video Encoder: 8-bit RGB in GL memory (a GPU Vision Mixer's output) is converted to NV12 on the GPU before it is downloaded, for encoders that take system memory, when the profile is `auto` or another 8-bit 4:2:0 one. On Mesa's Intel driver the RGBA download was slow enough to hold a mixer with three encoders at half its frame rate. Needs GStreamer 1.24; older versions download as before (#1718)
- Live Recorder, MKV: a file that holds audio from just before its first video keyframe now starts at that audio. Before, that audio played late, at time 0, and `start_running_time_ns` and `start_utc_us` in `RecorderFileChanged` were late by as much (19 ms in the case seen). For such a file both values are now earlier. An MKV file is now reported when its first cluster is complete, not as the cluster starts. No schema change, description text only in `openapi.json` (#1836)
- WHIP Input: a session's video no longer stops for good when the publisher's stream makes the receiver open a second RTP payload type that nothing reads, such as a RED packet (#1730)
- Audio Encoder: AAC encoded with `faac`, which the block picks on macOS with Homebrew's GStreamer, is no longer late by the encoder delay. The block now moves its output 1024 samples earlier (21.3 ms at 48 kHz, 23.2 ms at 44.1 kHz), as it already does for `voaacenc` and `fdkaacenc` (#1747)
- WHIP Input: a publisher session that never delivers any media its endpoint takes (nothing at all, or only video to an audio-only endpoint, or only audio to a video-only one) is now ended 45 s after it is created, and its slot freed. Before, it held the slot until the WebRTC connection failed. `WhipSessionEnded` reports it as `idle_reaped`. Sessions that have sent media, and takeover by a new client, behave as before (#1037)
- Video Encoder: the block's rate control (CBR, VBR, CQP) is now applied to the Intel Quick Sync encoders, on Windows and Linux. Before, they kept the element's default whatever the block asked for. A mode the element does not list is logged and left at the default (#1719)
- Intel Battlemage on Linux: 720p H.264 from the Video Encoder had wrong colours, because `vah264enc` was picked and the iHD driver gets its chroma offset wrong (intel/media-driver#2120). Strom now raises `qsvh264enc` to rank 257 on a Battlemage GPU, so the hardware or automatic preference uses Quick Sync for H.264. A rank set for `qsvh264enc` in `GST_PLUGIN_FEATURE_RANK` is left alone, and `STROM_QSV=off` still disables Quick Sync. Other GPUs, H.265 and AV1 are unchanged (#1719)
- WHIP Input: a publisher whose video offer has no H.264 (VP8, VP9 or H.265 only) is now refused with `422` and a message naming the supported codecs. Before, the offer was answered as accepted and no picture came out. An offer that has H.264 among others is unchanged. In audio+video mode the whole offer is refused, so a VP8 or VP9 publisher with Opus audio no longer connects at all (#1700)
- Media Player, Playlist mode with `sync` off: media is no longer lost when the outputs take it more slowly than the file is read. A full output queue now makes the player wait, so it plays at the rate of its consumers; before, the newest frames and samples were dropped with no message. A pause, seek, stop or file switch ends the wait. With `sync` on nothing changes (#1660)
- Strip Switcher: two cuts at nearly the same time could shut the gate of the input the second cut had just opened, so that input showed no frames until the second cut finished. A cut now keeps open what another cut in progress shows (#1333).

### Changed
- Flow start: an exact repeat of a link into one named sink pad is now dropped before auto-tees are inserted, and each dropped link is logged. A repeat that gets a request pad of its own (no sink pad named, a `%u` name, or into `mpegtsmux` or `glvideomixerelement`) is kept. Block health docs now name a link that never formed as a cause of `failed`. Description text only in `openapi.json` (#1819)
- System clock health: a clock the kernel reports as unsynchronized is now Degraded, not Bad, while its max error is at most 500 ms and its offset at most 1 ms. The finding says that Strom cannot confirm that a time service keeps the clock right. Over either limit it stays Bad, and a TAI offset of 0 still keeps it from Healthy. No REST, schema or event change: `GET /api/system/clock` reports what the kernel says, as before (#1698)
- TAMS Output, MPEG-TS container: the PTS and DTS of every segment are now the flow's TAI timestamp at 90 kHz modulo 2^33, so the first video PTS matches the start of the segment's `timerange` (TAMS app note 0002, "Timing in MPEG-TS"), and each segment is registered with a `ts_offset`, the last 33-bit rollover before its start (`POST /flows/{id}/segments` gains the field). Before, the PTS was the flow's running time plus the muxer's own base, and no `ts_offset` was sent. A gateway that does not store `ts_offset` still gets segments whose PTS fits their `timerange`. Segments parked on disk before the upgrade keep their old PTS and are registered without `ts_offset`. MP4 segments are unchanged. Strom's own replay reader places frames by distance from the first PTS, so it plays old and new recordings alike
- Flow start: when a flow fails to start because an element cannot reach READY or PLAYING, the error's `details` now also names each block (or element outside a block) that posted a bus error during the start, with the element's error text, and says when an NVIDIA (`nvcodec`) element could not open a GPU session, e.g. `block 'enc_pgm': could not open a GPU session: Could not initialize supporting library`. The response shape, status codes and `openapi.json` are unchanged; a failure without a bus error reads as before (#1362).
- Audio Mixer: the main limiter now sits after the master fader and mute, not before them, so a master fader above unity (up to +6 dB) can no longer push program audio past the limiter's ceiling. The main meter still reads after the fader and the limiter. The limiter is on by default (`main_limiter_enabled` defaults to `true`, was `false`) and its threshold default is the shared -3 dB. Before, a hot mix with the limiter off, or a raised fader with it on, clipped the main output

### Upgrade notes
- Strip Switcher: a block with no `backend` value now builds as `auto`: on a host with the GL elements and hardware OpenGL its strip is composed on the GPU, elsewhere on the CPU, as before. The outputs stay in system memory either way. Set `backend` to `cpu` to keep the CPU compositor on every host. A block that sets `cpu` or `gpu` keeps it. Stored flows are not rewritten.
- Audio Mixer: mixer flows that do not set `main_limiter_enabled` are now limited at -3 dB after the master fader. Their main output is at most about -3 dBFS and can sound different on a hot mix; set `main_limiter_enabled` to `false` to keep the old, unlimited main bus. A flow that sets `main_limiter_enabled` itself keeps its choice, but its limiter now acts after the master fader. The default `stromdsp` backend's limiter already looks ahead 5 ms while off, so it adds no latency; the `lsp-lv2` backend is not checked for that

## [0.9.0] - 2026-12-18

### Added
- Replay still: `GET /api/flows/{flow_id}/replay-still/{source_id}?t=<ns>` (or `?utc=`) returns one JPEG, about 320 px wide, of a TAMS source at a time on the group's axis, for example a clip's thumbnail. A running flow with a replay player on a TAMS source gives the store, its credentials and the source's offset. Strom downloads the one segment that covers the time, decodes it on the CPU in a temporary pipeline that is not a flow, and stores nothing. One still is made at a time on the server; another request is refused at once with 429 `busy`. New feature string `still`; `api_version` stays 2. Additive: no existing route or field changes. See [REPLAY_API.md](REPLAY_API.md)
- Strip Switcher block: one strip picture of many sources and a cut-only program, with an optional second bus and strip sets. `buses` (1 or 2, default 1): with 2 the block has a second selector over the same inputs, the pad `prv_out` (same scaling, rate and caps as `pgm_out`) and, with `audio`, `audio_prv_out`, cut by the new live property `preview` (an input number, same bounds as `program`). `strip_sets` (default 1) and the live property `strip_set`: the strip keeps `strip_inputs` tiles and tile `i` shows input `strip_set * strip_inputs + i`, one live call moves every tile. Up to 40 inputs (four sets of the strip's ten tiles). One `PATCH` of the block's properties with `program`, `preview` and `strip_set` applies them in one call in that order and returns their values. Every selector is fed from its input's own tee, so selectors are never in series. Each input reaches a selector through a short leaky queue, so an input that is not selected cannot hold back the others; every selector also has a leaky queue behind its source pad and runs with `sync-streams` off, with one bus as with two, which avoids two input-selector stalls found while testing (see UPSTREAM_NOTES.md, Switching). With the defaults (one bus, one set) the block has one program selector and a strip of up to ten tiles; more than 40 inputs, a bus count outside 1-2 or more strip sets than inputs are refused with an error. `audio_rate` (default 48000, 8000 to 192000) sets the rate the audio of every input is converted to; the format and two channels stay fixed.
- Media Player, timeline mode: `layout_changes` (default off). On, a source may change picture size over time: each segment keeps the layout it decoded to and the output follows the frame shown, sending new caps downstream when it changes. Off, a segment decoded in another layout than the output's is refused, as before.
- Media Player, timeline mode: a looping cue keeps its first two seconds of segments decoded, so the loop's restart does not wait for a decode.
- Media Player, timeline mode: the live poll of a TAMS source is a long-poll. It sends `newer_than=<sec:nanosec>` (the live edge the index knows) and `wait_ms` to `GET /flows/{id}/segments`, a tams-gateway extension that holds the request until a segment is registered (or `wait_ms` passes), so a new segment is indexed when it is registered and not up to one segment later; the next poll goes out as soon as the last is back (at least 100 ms apart). `STROM_REPLAY_LONG_POLL_MS` sets `wait_ms` (default 3000, 0 = off: a plain poll at segment cadence as before). A gateway that does not know the parameters answers at once; when a held poll is answered without a new segment in under a quarter of the wait asked for (a plain listing takes 60-120 ms, so a fixed 50 ms never caught it), or three polls in a row are answered early without news, the player polls at segment cadence for 5 minutes and then tries the long form again. A long-poll that fails three times in a row makes the polls plain for five minutes (a gateway that answers the extra query parameters with an error).
- `STROM_ENCODER_PREFERENCE` (`software` or `hardware`) sets what `auto` means for Video Encoder blocks that do not ask for one themselves, for example so a development laptop never uses its GPU encoders. Unset, `auto` is unchanged (hardware first, then software).
- Media Player: timeline mode (replay). A player plays an indexed source (a TAMS flow, `tams+https://<gateway>/flows/<flow_id>`) on a timeline that can be scrubbed, jogged and played at any speed, from -8x to 8x. Players with the same `group` form a replay group with one cursor and one speed; the group shares TAI time, and each player has its own frame grid (**Output Framerate**). TAMS sources authenticate with the same properties as TAMS Output: `auth_mode`, `api_token` and `osc_service_id`. In a growing source, segments registered late are found, the live poll runs off the fetch loop, a decoder that hangs is bounded, and video that is not H.264 fails with an error that names it. See [MEDIA_LIBRARY.md](MEDIA_LIBRARY.md)
- Replay diagnostics (`GET /api/replay/{flow_id}/{group}/diagnostics`, or `?diagnostics=1` on the WebSocket): per angle the decoder, its workers, failed decodes, average and longest decode and the latest decodes per segment; for the group the live edge's age, step and when it last stepped
- Replay audio: a real-time Media Player in timeline mode with `audio` on decodes the source's AAC from the same segments and has an `audio_out` pad (48 kHz stereo, one buffer per video tick). It is heard at exactly 1x forward with the group's audio switch on (`{"cmd": "audio", "on": true|false}`, state field `audio`, default on) and is silence otherwise. The Strip Switcher has `audio_in_<n>` pads and `audio_pgm_out` with `audio` on: the program input's audio, cut with the video by `program`. The strip stays video only. The group state and the replay WebSocket's state carry `audio_levels`: per player with `audio` on, keyed by block id, `{"peak": [L, R], "rms": [L, R]}` in dBFS (floor -120) of the audio actually pushed, so a meter per camera reads -120 whenever it is silent; the peak falls about 20 dB in 300 ms.
- Replay audio tracks: the `audio` command takes an optional `audio_tracks`, a list of 0-based track indices heard by every player of the group (absent = all tracks, `[]` = silence; an index of 8 or more is refused with `out_of_range`, a player that lacks an index plays nothing for it). Before, a command with `audio_tracks` was refused as a whole. The state carries `audio_tracks` (`null` = all) and, per player keyed by block id, `audio_track_info` with the track `count` and `labels` (`null` until labels are read). A track that joins or leaves the choice crossfades over about 5 ms. New feature string `audio_tracks`; `api_version` stays 2. Additive: no existing field or command changes.
- Shared live lag (a replay group on the wall clock's live edge): a lag more than 30 s behind the wall clock is not recorded (a group on an old or ended flow sets none), the value drops when no live edge has been seen for 120 s, and a lag more than 5 s below the value is taken at once (a rise stays a drift at 5 ms a second). Before, a first sample from an old flow could keep the live line hours behind for a long time. A store whose real lag is over 30 s has no shared lag: its groups play from the edge their index knows.
- Replay control API, version 2: discovery (`GET /api/replay` with `api_version` and `features`, `GET /api/replay/{flow_id}`, `GET /api/replay/{flow_id}/{group}`), `POST .../command`, `GET .../state` and a WebSocket at `.../ws`, with one schema for REST and WebSocket. Times are `t`, nanoseconds on the group's axis as a string, with `utc` only for real TAI; no frame numbers. Commands: seek (to `t`, `utc`, `from_live_ms` or `rel_ms`), jog on the source or output grid, speed, ramps, cue and bounded play, live, end, marks (also at a given point), `follow_live`; every command can carry a `client_ref`, echoed in the response and in the events it causes. A typed state (motion, on air, range with a smooth live edge estimate that never steps back, angles, readiness, live margin, grids), numbered events (`ended`, `live`, `range_changed`, `ready`) with a cause, `lagged` when a socket drops events, and 409 `out_of_range` for a range outside the media. See [REPLAY_API.md](REPLAY_API.md)
- Media Player, timeline mode: replay group properties `live_margin_ms` (empty = the live edge's step + 400 ms, 800 to 3000 ms; a value over 60 000 is refused, as the `live` command refuses it), `follow_live` (off = review mode, never live by itself), `jog_grid` (`source` or `output`), `start_mode` (`paused`, `first` or `live`: live once every angle is ready) and `offset_ms` (trim: moves an angle on the group's time axis)
- Replay pages: an operator page for a replay group at `/player/replay/{flow_id}/{group}` (transport, angles through the vision mixer, marks and clips), and a diagnostics page at `/player/replay-diagnostics/{flow_id}/{group}` (the old `/player/replay-lab/...` redirects there): latency from command to screen, read from the burned-in Reference Timestamp code or the test bitstrip, with a breakdown (server, pipeline, browser), random-seek runs, TAI and UTC per angle and their offset, the live edge (known, estimated, age, step) and margin, gaps per angle, and per-segment decoding
- Reference Timestamp block: stamps each buffer with its clock time (UTC or TAI) as a `GstReferenceTimestampMeta`, and can burn that time into the picture. Branches of one flow stamp equal running times alike, also after a clock jump. A capture time set upstream wins, converted to the block's timescale. With burn-in, GPU memory and any raw pixel format are adapted, and encoded video fails the flow with an error that says so. In a non-live flow the preroll frame is not stamped
- TAMS Output: segments are cut on a TAI grid, and `segment_duration_ms` allows segments shorter than a second. The block asks upstream for a keyframe on each grid point, warns when a boundary still leaves the grid, and writes video `essence_parameters` on its flows
- Video Encoder: `min_keyframe_request_interval_ms` (default 1000, at most 60000; 0 honours every request) sets the floor on keyframes forced by downstream requests, which was a fixed 1 s
- Replay page: a margin selector next to LIVE (0.5 to 2.0 s, kept in the browser) sets `margin_ms` for every `live` command, and changing it while following live re-sends `live`. The page shows the margin in use when the server's differs, warns when the margin is under the live edge's step plus 0.3 s, and while following live the timeline puts the playhead the margin in from its right edge
- API: `GET /api/flows/{flow_id}/blocks/{block_id}/pgm-endpoint` returns the WHEP endpoint fed by a vision mixer's PGM output, like `multiview-endpoint`
- Media Player: a timeline player has a Replay button in the properties panel that opens the replay page for its group, and a Diagnostics button that opens the diagnostics page
- TAMS Output sends an `X-Idempotency-Key` with each segment registration, derived from the flow, object and timerange, so a retry of the same segment carries the same key. A retry after the store answered with a failure (a 200 partial failure or a 4xx) gets a new key, since a store may replay the cached failure to the same key. A 409 (OpenTAMS: a try with the same key is still in flight) is retried with the same key, and the segment is kept rather than discarded. Stores that require it (OpenTAMS) accept the segments; others ignore the header
- TAMS Output: audio `essence_parameters` (`sample_rate`, `channels`, `codec_parameters`) as the TAMS audio flow schema requires, and `audio_labels` (e.g. `PGM,IS`) and `audio_languages` (e.g. `swe,eng`) per audio track. Labels must be unique and not `video` or `audio-<k>`, neither list may have more entries than there are tracks, and a language is written in the ISO 639-2 form the container uses (`deu` is `ger` in MPEG-TS). In MPEG-TS each track has a fixed PID (video 0x41, audio 0x42, 0x43, ...) and its ISO 639 language descriptor, and the muxed flow collects one segment-less member flow per track (`flow_collection` with role, PID and channel range); a member that fails to register is tried again at the next segment; in MP4 the label is the audio flow's role
- TAMS Output: `retention_s` (Retention), a rolling buffer. Set (at least 30 s; 0 = off, the default), the block deletes the segments of its TAMS flows that end more than that long ago, through the store's index (`DELETE /flows/{id}/segments?timerange=_<cutoff>)`), so the store removes the media objects no other flow references and a clip copied into its own flow survives. The cutoff is on the segment grid, so video and audio flows lose the same segments. It runs off the streaming thread every tenth of the window (5 to 60 s), only while the flow runs (in offline mode, until the input ends); a failing store is logged and retried on the next round, never stops the recording. With a `tams_key` the flows outlive a run, and earlier runs older than the window are deleted too. A hook for ranges that must survive (clips) exists in the code; nothing sets it yet
- Media Player, timeline mode: the timeline's start follows a store that deletes old media. The start is looked up every 10 s, and at once when a fetch finds a segment gone (404/410); what was deleted leaves the index and the cache, a paused cursor or a seek into it lands on the new start, and a gone segment is not retried or counted as a fetch error
- Replay control API: the angle state has `available_from`, the instant where the angle's buffer starts now (follows retention), and the diagnostics count `gone_segments` per angle, segments a fetch found deleted from the store. The diagnostics page shows both
- TAMS Output: `tams_key` (TAMS Key), an optional key that every TAMS id of the block (source, flows, track and Multi-Flow members) derives from instead of the block id. A product that creates a new Strom flow with new block ids for each run (Open Live, on every activation of a production) sets a key that is stable for it, e.g. `<production id>/<source>`, so a restarted production writes to the same TAMS flows and replay keeps the earlier recording. Unset, the ids derive from the Strom flow id and the block id. `tams_source_id` still sets the source id, and two running TAMS Outputs with the same key on one gateway are refused like two with the same block id, also two blocks of one flow (a copied block keeps its key). Set when the flow starts; not changeable while it runs
- Replay control API: switch a timeline player's source at runtime, without a flow rebuild, with `source {source, block?}` or as part of `cue {in, out, source?, block?}` (`block` may be left out when the group has one angle). The player keeps its decoders and output, fetches and decodes the new source at the cursor, holds its last picture until the new source has the frame, then shows it (event `source_changed`). A cue parks on its in point, so `cue {source}` then `play` starts from a decoded frame. Refused (409) in a group without a common time (`unanchored`); the new source must be in the player's store. A switch that cannot finish (not on real TAI, not decodable into the output's layout, no picture within 10 s) leaves the old source on (event `source_failed`). The angle state has `source` and `pending_source`; feature `source_switch`. See [REPLAY_API.md](REPLAY_API.md)
- Replay control API: a clip queue in the engine. `cue_next {in, out, speed?, end_action?, source?, block?, replace?}` queues a clip to play when the clip playing (the group's cue) reaches its out point, and `clear_queue` empties the queue. The swap is on the running time the out point is reached, so every angle changes on the same tick, without a gap: each player prepares the next clip while the current one plays (a second lane fetched and decoded at the clip's in point, with the clip's source or the one shown) and shows it from the tick the clip starts. Each clip has its own speed; with nothing queued the ending clip's `end_action` applies (with a clip queued, also over `loop`). Events `ended` and `item_started` carry the clips' `client_ref`; the state has `queue {clip_ref, waiting}`. `live`, `end` and any command that drops the cue (`uncue`, a seek or jog out of it) empty the queue. The playlist stays the client's. Feature `cue_next`. See [REPLAY_API.md](REPLAY_API.md)
- Replay: a time offset per source for the whole flow, the flow property `source_offsets_ms` (source URI or id to ms). Every timeline player that shows the source uses it, in every group, after a source switch and for a queued clip on that source; a running flow's players move at once when it changes. `GET`/`PATCH /api/flows/{flow_id}/source-offsets` reads it and sets or removes (`null`) entries. A player's own `offset_ms` is now the fallback for a source the flow does not list, so existing flows work as before. Feature `source_offsets`. See [REPLAY_API.md](REPLAY_API.md)
- API: `GET /api/flows/{flow_id}/blocks/{block_id}/whep-endpoint?pad=<output pad>` returns the WHEP endpoint fed by an output pad of any block, with the same search as `pgm-endpoint`. The replay page uses it to show each player's own WHEP output when the flow has no vision mixer

### Changed
- Strip Switcher: an input that nothing shows is not processed. An input is shown when it is on `program`, on `preview` or a tile of the current strip set (with one set, one of the first `strip_inputs` inputs). The video buffers of any other input are dropped in front of its GPU-to-system download and converter, so a hidden input costs no download and no conversion; events still pass. The shown set is recomputed when the block is built and on every `program`, `preview` and `strip_set` change: a gate opens before the selector switches to its input. Outputs, pad names, element ids and properties are unchanged.
- API: `multiview-endpoint` and `pgm-endpoint` respond with `WhepEndpointResponse` (same JSON shape; `MultiviewEndpointResponse` remains as an alias)
- TAMS Output: parked segments are uploaded by one server-wide background drainer instead of each flow's uploader, so a backlog no longer holds back the live edge (after a long store outage the live uploads lagged 5 to 13 s while the backlog drained). The live uploader only uploads new segments and parks those it cannot upload. The drainer starts with the server and uploads parked segments whether or not their flow runs, also for a stopped or deleted flow: one at a time, flows in turn, oldest first, and never while a live uploader has segments waiting in its queue (one drain upload may run beside a live upload in flight). A failing gateway backs off, up to 2 minutes. Each flow directory gets a `park.json` with what the drainer needs (gateway, TAMS flow and its spec, auth mode), without secrets. Credentials come from memory or the environment: the PAT set with `PUT /api/osc/pat/{key}` or `STROM_OSC_PAT`, the block's own token while the server has run the flow, or `STROM_TAMS_API_TOKEN` for an allow-listed gateway; without them the segments wait, and setting a PAT wakes the drainer
- TAMS Output: parking has server-wide limits instead of a per-flow cap. All parked segments under the park root together are capped by `STROM_TAMS_PARK_MAX_TOTAL_MB` (default 10 % of the volume, at most 32 GiB), and parking keeps `STROM_TAMS_PARK_MIN_FREE_MB` free on the root's volume (default 10 % of the volume, at least 5 GiB and at most 32 GiB). A value that is not a whole number of MiB is warned about and the default used. Past either, the oldest parked segments of the whole server, of any flow, are deleted, so every flow keeps the same window back in time; when deleting all of them would not be enough, nothing is deleted and the new segment is dropped with an error instead of parked, and the flow keeps running. A segment that is parked already (a retry) takes no new space and is never deleted for it. Parked segments and their sidecars are synced to disk, and a park never runs on a GStreamer streaming thread. A warning is logged at 50 % and 80 % of the cap, an error when segments are deleted for space. `STROM_TAMS_PARKED_MAX_MB` and `STROM_TAMS_PARKED_MAX_SEGMENTS` no longer cap by default (were 8192 MiB and 20000 per flow); set, they still cap each flow
- TAMS Output keeps its segment files, parked ones included, in `<data_dir>/tams-park/<TAMS flow id>_<gateway hash>` instead of `<temp dir>/strom-tams-<block>-<suffix>`, so parked segments survive a reboot and a recreated Strom flow that writes the same TAMS flows to the same gateway finds its backlog. A run that writes the same TAMS flow to another gateway gets a directory of its own, so a backlog is always uploaded to the gateway it was parked for. `STROM_TAMS_PARK_DIR` sets another root. Directories of the old layout are not migrated; a warning at startup lists those that still hold parked segments
- Media Player: an explicit `mode` property (`playlist`, `stinger`, `timeline`) selects what the block does, and the properties panel shows only the properties of that mode. `stinger_mode=true` becomes `mode=stinger`. The Playlist button and transport controls are hidden for a timeline player
- TAMS Output: `segment_duration_ms` (default 2000, at least 200) replaces `segment_duration_secs`
- Video Encoder: the keyframe-request floor applies only to requests for a keyframe now (a WebRTC viewer's PLI). Requests for a keyframe at a given running time (TAMS Output's grid, `splitmuxsink` in a segmenting recorder) always pass. A request for a keyframe now that comes within the floor is held back and sent when the floor runs out; a keyframe forced by a scheduled request also counts towards the floor. The GStreamer base-class property `min-force-key-unit-interval` delayed both kinds, which moved TAMS Output's segment boundaries off its grid
- TAMS Output cuts segments itself instead of with `splitmuxsink`, and registers each segment as soon as the frame after it arrives instead of one GOP later
- Media Player, timeline mode: decoded frames stay in GPU memory when the decoder and the flow downstream both take it: CUDA memory from `nvh264dec` (a GL consumer such as the vision mixer brings it into GL with `cudadownload`, by CUDA-GL interop), GL memory from `vtdec_hw` (sharing the flow's GL context). The frame store holds those buffers, so a frame is no longer downloaded to RAM, copied and uploaded again. Other decoders and system-memory consumers keep NV12 in system memory. `STROM_REPLAY_FRAME_MEMORY` (`auto`, `system`, `cuda`, `gl`) narrows the choice, and `STROM_REPLAY_DECODED_MB` budgets the memory the frames are in
- TAMS Output: segment files carry a per-run id in their name (`seg_<run>_<n>`), so a new run in the same directory never overwrites segments an earlier run left parked
- Replay page: the timeline window keeps the playhead in its right half. Near live the window ends at the live edge; further behind, the playhead stays in the middle and a LIVE tab at the right edge shows how far live is past the scale (click to go live). A finished recording ends the window at its last frame

### Fixed
- TAMS Output: a failure in its own branch (a muxer or segmenter answering an error) stays in that branch. The input drops its buffers from then on, and the source and the other branches on the same tee keep running. Before, the error went back through the tee and stopped them (#962, #1354). Reporting the failure to the user is not part of this change
- WHIP Input: a second "ICE gathering complete" on a publisher's WebRTC session no longer aborts Strom. The WHIP server in `whipserversrc` panics on it inside a GStreamer callback (gst-plugin-webrtc 0.15.4), which ends the process and every flow in it. The block now lets the first one through and drops later ones, with a warning (#1289, see UPSTREAM_NOTES.md)
- Replay audio: an object with no audio (a video-only source with `audio` on) gives no audio, not a data stream error for every segment; an audio pad is recognised by its name when its caps are not set yet.
- Replay: ending a `follow` (a leader that is gone, or `unfollow`) ends only the follow it looked at, so a `follow` applied in between is not wiped; `unfollow` answers 409 when the follow changed meanwhile.
- Replay: two flows that play live from the same TAMS store (a program and a preview) kept the cursors one segment apart, each having anchored on the live edge its own index poll had seen. With real TAI the live point is now taken from the wall clock less the least lag any group of the store has seen, and less a segment, so every group of a store has the same cursor to within about 40 ms, and it moves smoothly (no step: drifts at most 20 ms per second, holds at the end of the media on a late poll). The margin keeps its meaning (behind the live edge) and wants to be at least one segment; with less, or with no newer media, the cursor stays on the media the index has.
- Graceful shutdown (SIGINT/SIGTERM): blocks of running flows get to finish their output before Strom exits, the same as when a flow is stopped, so a restart or deploy no longer cuts off a recorder's last fragment. The flows' stop drains run in parallel, at most 10 s in all; a flow with auto-restart still starts again with the next process. No flow starts once shutdown has begun, and a second signal exits at once. Docker's default 10 s `stop_grace_period` can kill Strom before a drain is done: hosts that record should set it to at least 15 s (`docker run --stop-timeout 15`, Kubernetes `terminationGracePeriodSeconds`), see [DOCKER.md](DOCKER.md#stop-grace-period)
- Stopping a flow: an error the flow keeps running after no longer makes a later stop skip the blocks' stop drains, which cut off a recorder's last fragment. Only an end of stream of the whole flow, or a pipeline that left PLAYING, skips them (#1285)
- Stopping a flow completes when the HTTP client disconnects during the stop. The request used to be cancelled after the stop drains and skip the rest of the teardown, leaking the vision mixer overlay thread, the flow's endpoints, its bus watch and its CPU cores, and leaving the flow saved as running (#1285)
- TAMS Output: without a `tams_key`, two Strom flows with a TAMS Output of the same block id wrote to the same TAMS flows (the second was refused at start). The TAMS ids now derive from the Strom flow id and the block id
- TAMS Output: the drainer of parked segments no longer starves beside healthy live uploads. It paused while any live uploader had a segment waiting, which with several cameras and short segments is nearly always (one segment waiting per uploader is the steady state): on four cameras of 500 ms segments it uploaded one parked segment per 13 s. It now pauses only while one live uploader has 2 segments waiting (live is falling behind; `STROM_TAMS_DRAIN_LIVE_BEHIND`), uploads at once when none waits, and otherwise uploads after holding back for at most 1 s (`STROM_TAMS_DRAIN_MAX_WAIT_MS`)
- TAMS Output: a flow fails to start when one of its TAMS Outputs would write to a TAMS flow that a TAMS Output of another running flow already writes to on the same gateway, with an error that names both. TAMS flow ids derive from the block id, which is only unique within a flow, so two flows with a TAMS Output of the same id used to interleave their segments in one TAMS flow
- Replay page: the zoom buttons under the timeline, the header timecodes and the transport buttons no longer shift when a label changes (LIVE or a time, Play or Pause); the timeline row is a three-column grid and the changing labels have fixed widths
- WHEP Output: a viewer whose ICE gathering reports `complete` a second time no longer aborts Strom. The WHEP signaller in gst-plugin-webrtc 0.15 panics on it inside a GObject callback; seen when viewers connect and drop within a second
- TAMS Output: the last segment of a run ends at its last frame, the open segment is finished when the flow stops, the mapping from running time to TAI is re-anchored after a sleep or clock jump, and the frame rate and size written to the store follow the flow
- TAMS Output: segments are parked on disk instead of dropped when the store is unreachable, a channel is full, or the store answers 401/403, and are uploaded later without holding back new segments. A 404 for the flow creates the flow again, registration is idempotent, and slow clock drift no longer re-anchors the TAI mapping
- OSC: SAT freshness is judged on the wall clock, and a request that gets 401 is retried once with a new SAT
- TAMS Output: what is parked on disk can be capped per flow directory, by `STROM_TAMS_PARKED_MAX_MB` and `STROM_TAMS_PARKED_MAX_SEGMENTS` (off unless set; the server-wide limits always apply); past the cap the oldest parked segments are deleted, with an error. A parked segment that keeps failing waits longer before its next try (backoff per segment), so it no longer holds back the others
- TAMS Output: a parked segment's `.meta` sidecar is JSON and is written to a temporary file and renamed, so a sweep never reads one half written. Sidecars in the old format are still read
- OSC: the gateway host is taken from the parsed URL before a SAT is sent. User info that looks like an OSC host (`https://x.svc.auto.prod.osaas.io:pw@evil.example/`) passed the check and the SAT went to the other host; a gateway URL with user info is now refused
- TAMS Output: in OSC PAT/SAT mode a SAT goes only to an HTTPS OSC instance of its service, also when the OSC Service ID is set explicitly. A gateway outside OSC that should get SATs is allowed with `STROM_TAMS_ALLOWED_GATEWAYS` (comma-separated URLs) or by being `STROM_TAMS_GATEWAY_URL`. A gateway URL without a scheme fails with a message that it must be an absolute `https://` URL
- OSC: a SAT is refreshed before its own `exp` when that comes sooner than the usual 50 minutes, and never after it
- Vision mixer: `pgm-endpoint` and `multiview-endpoint` find a WHEP output behind a pad linked more than once or a block with several outputs (breadth first, not only the first link)
- Vision mixer: the WHEP search stops at blocks that combine inputs (compositor, audio mixer/router, vision mixer), follows the matching output of a block with several inputs, and returns no endpoint while the nearest WHEP output is not started
- Replay WebSocket: the socket is closed with a close frame when its group's flow stops, not dropped
- Replay and replay diagnostics pages: WHEP playback uses the server's ICE and TURN servers from `/api/ice-servers` (`STROM_SERVER_ICE_SERVERS`), like the WHEP player page. Without them ICE failed behind a firewall that only lets TURN through
- Replay page: the angle buttons under the monitors are no longer covered by them when the window is short or narrow (the stage's grid rows take their content's height)
- Replay diagnostics page: TAI times show nine nanosecond digits (`1795719399:071504047`, not `1795719399:71504047`), and numbers that update use tabular digits, fixed decimals and fixed or minimum widths, with the tables at content width, so the layout no longer moves as values change

### Upgrade notes
- TAMS Output: without a `tams_key`, the TAMS source and flow ids now derive from the Strom flow id and the block id, not the block id alone, so a running TAMS Output continues its recording in new TAMS flows after the upgrade. The earlier flows stay in the store as they are. Set `tams_key` to keep writing to the same TAMS flows across new flows
- TAMS Output: parked segments have server-wide limits instead of a per-flow cap by default (was 8192 MiB and 20000 segments per flow). They apply from the first park after an upgrade: parked segments over them are deleted then, oldest first. Set `STROM_TAMS_PARK_MAX_TOTAL_MB` or `STROM_TAMS_PARK_MIN_FREE_MB` to change them. `STROM_TAMS_PARKED_MAX_MB` or `STROM_TAMS_PARKED_MAX_SEGMENTS`, when set, still cap each flow, and parked segments over that cap are deleted, oldest first, on the drainer's first rescan
- Saved flows and flows sent through the API with `stinger_mode` are rewritten to `mode` when they are loaded or saved, with a log line per block. The stinger API now asks for "Mode set to Stinger clip source"
- TAMS Output: saved flows and flows sent through the API with `segment_duration_secs` are rewritten to `segment_duration_ms` (seconds × 1000) when they are loaded or saved, with a log line per block
- Video Encoder: scheduled keyframe requests are no longer held back by the 1 s floor. An encoder that feeds a recorder which asks for keyframes at given times (TAMS Output, a segmenting recorder) now makes every keyframe it is asked for, so such a flow can get more keyframes than before. WebRTC PLIs are limited as before

### Documentation
- REPLAY_API.md: driving a replay group over HTTP or WebSocket
- MEDIA_LIBRARY.md: the Media Player's modes, and timeline mode
- BLOCK_GUIDELINES.md: a block that writes files through a muxer finishes the open file when its flow stops
- UPSTREAM_NOTES.md: `GstSystemClock` TAI on macOS, `vtdec_hw` at EOS, `splitmuxsink` closing a fragment one GOP late, `appsrc` linking to `mp4mux`'s audio pad, `min-force-key-unit-interval` delaying scheduled requests, and the WHEP signaller's panic on a second ICE `complete`

---

## [0.8.4] - 2026-11-18

### Fixed
- MPEG-TS/SRT Input: with `ignore_pcr` (the default since 0.4.10), tsdemux anchored every stream once, on the first PES it parsed. A sender that sends video further ahead of its PTS than audio could have its audio stamped hundreds of milliseconds before it arrived, for the whole connection, and a mixer dropped that input without a word (#1265). The block now retimes its output from when the SRT data arrives: the stream that arrives latest sets one shared offset, so A/V sync is kept, and it lands `arrival_margin_ms` (100 ms) inside the configured SRT latency. Video with B-frames keeps its timing. New block properties `arrival_retiming` (default on; off restores the old behaviour) and `arrival_margin_ms`. Streams the old anchor placed too early now get some extra delay (#1272)

### Documentation
- UPSTREAM_NOTES.md: tsdemux `ignore-pcr` anchoring, `srtsrc` timestamps and reported latency, and a `srtsrc` stop that can hang with `keep-listening` (#1272)

---

## [0.8.3] - 2026-11-16

### Fixed
- MPEG-TS/SRT and EFP/SRT Output: a caller or rendezvous output without a peer no longer keeps a CPU core at 100 %, for example while nobody is connected on the other side of an SRT relay. On GStreamer 1.24 and later a calling `srtsink` always waits for its connection; the block's `wait_for_connection` setting now applies to listeners only (#1270)
- Startup: a Kubernetes service link value such as `STROM_PORT=tcp://192.0.2.10:8080`, injected when a Service is named `strom`, is ignored with a warning instead of crashing Strom; the port then comes from `STROM_SERVER_PORT`, the config file or the default (#1269)
- Docker: the images find an NVIDIA driver mounted at `/usr/local/nvidia` (Kubernetes device plugins without the NVIDIA container toolkit), so NVENC/NVDEC, NVML and EGL work there; `strom-full` no longer puts an empty element in `LD_LIBRARY_PATH` and `GST_PLUGIN_PATH` (#1268)

### Documentation
- DOCKER_GPU_SETUP.md: Kubernetes GPU nodes (#1268)
- DOCKER.md: Kubernetes service links and `STROM_PORT` (#1269)

---

## [0.8.2] - 2026-11-13

Strom can run where its own ports cannot be reached from outside (Kubernetes, NAT, Docker on a bridge network): SRT blocks dial out through named SRT relays ([srt-splice](https://github.com/Eyevinn/srt-splice)), and `GET /api/capabilities` tells clients what works on the network Strom runs on. See [CLOUD_CONNECTIVITY.md](CLOUD_CONNECTIVITY.md) and [SRT_RELAY.md](SRT_RELAY.md).

### Upgrade notes
- **`srt_uri` is checked the way GStreamer reads it** (#1262). GStreamer silently ignores some mistakes, so a URI that looked encrypted could run unencrypted. A flow whose `srt_uri` has a wrong-case key or mode, a duplicate key, a bad percent escape, or a passphrase outside 10–80 bytes now fails to start instead of running with the value ignored. Check saved flows with SRT blocks before upgrading.
- **A query key without a value is refused** (#1262): `srt://:5000?latency` segfaults GStreamer 1.28.6 in the srt plugin. The SRT blocks, the Media Player and the stinger analysis now refuse such a URI with an error that names the key.
- **New configuration**, all optional; without it Strom behaves as before:
  - `[network] inbound_reachable` / `STROM_INBOUND_REACHABLE` (default `true`). Set `false` in Kubernetes or behind NAT: SRT listener and rendezvous are then reported as unavailable, and the UI warns on them (#1260).
  - `[relays.srt.<name>] public` / `internal`, and the environment variables `STROM_SRT_RELAY_PUBLIC` and `STROM_SRT_RELAY_INTERNAL` (the `default` relay) and `STROM_SRT_RELAYS=name=public[|internal],...` (named relays) (#1262).

### Added
- SRT relays: `srt_uri` `srt+relay://<id>[@<relay>]` in the MPEG-TS/SRT and EFP/SRT Input and Output blocks dials a named relay as a caller, so the block needs no port the outside can reach. The properties panel edits `srt_uri` as fields (Listener / Caller / Relay), with copy address, QR code and VLC for the address the other side dials, and warnings for no passphrase, a short or reused id and an unknown relay (#1262)
- API: `GET /api/capabilities` reports inbound reachability, the port pool, the SRT modes that can work, the configured SRT relays (name and public address) and whether ICE servers are configured, never ICE credentials or internal addresses (#1260)

### Fixed
- MPEG-TS/SRT and EFP/SRT Output: an output in caller or rendezvous mode without a peer no longer stalls the rest of the flow; it drops only its own data, through a leaky queue bounded by time from the pipeline latency (#1261)
- Video Encoder: AV1 with `tune=zerolatency` starts on SVT-AV1 before 4.0, which includes the Windows GStreamer build and Ubuntu 26.04 (#1249)

### Security
- SRT URIs, stream ids and relay ids are redacted in logs, and the passphrase is masked on screen (#1262)

### Documentation
- CLOUD_CONNECTIVITY.md: srt-splice for SRT and [uTURN](https://github.com/Eyevinn/uturn) for WebRTC, each on one public UDP port, also as managed services in Eyevinn Open Source Cloud (#1263)
- SRT_RELAY.md: deploying SRT relays on bare metal, Docker Compose, Kubernetes and OSC (#1262)
- Block guidelines: a sink that can block on the network must not stall the flow (#1261)

### CI
- Run Check (Linux) and the GStreamer 1.22 floor check in prebuilt GHCR images (#1247)
- Run clippy beside the tests, skip docs-only changes, build ARM64 after merge (#1248)
- macOS timing tests vs the virtual runner (#1249)
- Tests: run the integration tests as one binary (#1251)
- Tests: bound the WHEP Output AV1 size-change teardown; skip it on macOS CI (#1255)

---

## [0.8.1] - 2026-11-10

### Fixed
- Live Recorder: a video that runs behind the pipeline (a mixer and an encoder with lookahead) is no longer shut out of the recording after a short stall (#1242)
- Thread priority: the internal pipelines of Media Player, WHIP Input and WHIP Output now run at the flow's thread priority and CPU affinity, and show in its thread registry (#1241)
- Local Input: a Mac camera reports the latency it actually has (150 ms minimum), so an encoder and SRT Output no longer drop its frames as late (#1244)

### Changed
- Dependencies: strom-dsp v0.2.4, faster on x86 with bit-identical output (#1239)

### Documentation
- CLAUDE.md and the PR template: lessons from a bug or review go into the repo in the same PR, not into an agent's local memory (#1235)

---

## [0.8.0] - 2026-11-06

The Docker images move to Ubuntu 26.04 and GStreamer 1.28, and most blocks now emit video in the memory they produce it in (GL, CUDA, D3D) and adapt their own inputs. WHIP Output sends video and WHEP Input decodes it. strom-dsp is the audio mixer's default DSP backend, and a new Audio Processor block (experimental) takes a programme to a loudness target. The Video Encoder uses Media Foundation hardware encoders on Windows and gains VP8. This entry covers everything since 0.7.2, including the 0.8.0-alpha.1 to alpha.5 prereleases.

### Upgrade notes
- **GStreamer:** 1.28 is the target and 1.22 the floor; `install.sh` warns below the floor (#1122). The Docker images move from Ubuntu 25.10 to 26.04 LTS (#1124).
- **Audio Mixer DSP backend:** a mixer without an explicit `dsp_backend` now uses strom-dsp (#1214). The built-in `rust` backend (lsp-plugins-rs) is removed, and `lv2` is renamed `lsp-lv2`; saved flows with `rust` or `lv2` are rewritten to `stromdsp` and `lsp-lv2` on load (#1226). Strom does not ship the LSP LV2 plugins: install them on the host, or build your own image on top of Strom's. On strom-dsp the main limiter holds its threshold as a ceiling, its 5 ms lookahead adds 5 ms latency to the main bus also while disabled, and turning a stage on or off fades. Compressor thresholds sound as before.
- **Vision Mixer:** the GPU backend emits GL memory, and the `gl_download` property is removed. Downstream blocks download it themselves (#1119).
- **Video Encoder:** with profile `auto`, VP9 stays at profile 0 and AV1 at Main, whatever the input's pixel format. Set `profile=none` for the old free negotiation (#1215).
- **Block properties:** at flow start, a stored property value that its condition rules out (a setting that does not apply to the chosen codec or preset) is left out, and the block uses its default (#1220).
- **Media Player:** network sources read 10 s ahead by default (`read_ahead_s`, at most 120 s), held in memory. Set 0 for the old behaviour (#1222).
- **HTTP:** libsoup is forced to HTTP/1.1, for `souphttpsrc` and the HLS/DASH segment downloads. Set `STROM_SOUP_HTTP2=1` to use HTTP/2 again (#1225).
- **Windows, Intel QSV:** on Core Ultra GPUs (Meteor Lake, Arrow Lake, Lunar Lake) with an Intel driver older than 32.0.101.9150, the `qsv` plugin is disabled, because it corrupts the heap. `STROM_QSV=on` or `off` overrides the check (#1178, #1184, #1209).

### Added
- WHIP Output: send H.264, VP8 and VP9 video alongside audio (#1086)
- WHEP Input: decode video to `video_out` outputs (#1085), and give the outputs to the streams that are sending: a silent stream frees its output after `video_stream_timeout_ms` (#1161)
- Audio Processor (experimental): a broadcast processor from strom-dsp, with loudness AGC, multiband compressor and true-peak limiter, presets for EBU R 128, ATSC A/85, streaming and speech, and meters (#1216); spike guard, expander, clippers, clip budget governor and a low-latency mode (#1218)
- Audio Mixer: strom-dsp as the default DSP backend (#1214), updated to strom-dsp v0.2.2 and v0.2.3 (#1224, #1230)
- Video Encoder: Media Foundation hardware encoders on Windows (#1210)
- Video Encoder: VP8, live libvpx settings for VP8 and VP9, and the VA low-power and V4L2 VP9 encoders (#1227)
- Video Encoder: a `level` property for H.264 (default `none`) (#1219)
- Video Format: scale video where it is, with GPU memory scaled on the GPU (#1117)
- Media Player: read ahead on network sources (#1222)
- MPEG-TS/SRT Input: map audio outputs to streams in PID order (#1120)
- Blocks: properties and enum options show only when they apply to the other settings (#1220)
- EFP: enabled on Windows, with gst-plugin-efp v0.4.1 (#1094)

### Fixed
- Vision Mixer: emit GL memory (#1119), download GPU memory on the CPU mixer's own inputs (#1121), and the GL PGM mixer no longer waits on the multiview to allocate (#1171)
- Compositor: download GPU memory on the CPU backend's own inputs (#1138)
- Inter Input: download GL memory that arrives from another flow (#1118)
- WHIP Input: emit the decoder's video without a converter (#1128)
- WHEP Output: follow H.264 and H.265 level changes mid-stream, and fail the flow with a clear error on a change the sink cannot follow (#1219)
- Local Input: emit video as the source delivers it (#1129), and hold audio and video in a queue so the block reports the latency it can wait (#1168, #1213)
- NDI: adapt NDI Output's video input, and emit NDI Input's video as it arrives (#1134)
- DeckLink Output: adapt the video input to the configured mode (#1131), and adapt its audio (#1168)
- MPEG-TS/SRT Output: build one video input per track (#1150, #1169)
- Video Format: offer the output size and format to a producer that can choose (#1159)
- Pipeline: recalculate latency when an element posts a LATENCY message, so a live source into Video Encoder and SRT Output no longer drops frames to QoS (#1208)
- Buffer age: count samples for buffers ahead of the clock (#1198)
- Thumbnail tap: scale GL memory in any format or texture target (#1140); detach the branch without the state lock, drop the picture when it detaches, start it before the tee feeds it, and never serve a picture older than `max_age` (#1187, #1189, #1201, #1194); log a thumbnail's 504 at DEBUG (#1193)
- Audio Mixer: load current values when the mixer editor opens (#1221)
- Media Player: a parked stinger clip no longer locks its file on Windows (#1174)
- Storage: one lock for the JSON storage's cache and file (#1207)
- GPU: find the GL renderer on GStreamer 1.28 (#1199)
- Frontend: the standalone native frontend gets a Tokio runtime (#1190), and text fields look editable in every theme (#1167)
- API: the element and pad property endpoints answer 404 for a missing flow, element or pad, as documented, instead of 400 (#1162)
- Windows: ship GIO's TLS backend and license texts, and report Media Player errors (#1079, #1170)
- Windows installer: build the MSI as a 64-bit package (#1155), and take the license texts from GStreamer's devel components (#1180)
- Build: `build.rs` watches the real git dir (#1191)

### Changed
- Docker: the images move from Ubuntu 25.10 to 26.04 LTS (#1124), and carry the tsdemux PTS rollover fix (#1132)
- GStreamer: 1.28 is the target and 1.22 the floor (#1122)
- Audio Mixer: lsp-plugins-rs is removed, and the `lv2` backend is renamed `lsp-lv2` (#1226)
- Video Encoder: VP9 stays at profile 0 and AV1 at Main by default (#1215)
- HTTP: libsoup uses HTTP/1.1 (#1225)
- Windows: Intel QSV is disabled only on Core Ultra GPUs with an old driver (#1178, #1184, #1209)
- Video adapt: one planner decides scaling, downloads and pins (#1137, #1141, #1146)
- GPU: retire the global `VideoConvertMode` (#1142)
- Release: a suffixed tag (`v0.8.0-alpha.1`) is published as a prerelease, not as latest (#1148)
- Dependencies: monthly round 2026-10 (#1002), utoipa 6 and utoipa-swagger-ui 10 (#1154)

### CI
- Check that Strom builds and runs on GStreamer 1.22, the floor, and test Linux and macOS on 1.28 (#1123, #1125)
- Windows: install GStreamer 1.28.8 from the Inno Setup installer (#1126)

### Documentation
- Collect upstream bugs and odd behaviour in `UPSTREAM_NOTES.md` (#1229)
- Keep block property descriptions short (#1223)

---

## [0.7.2] - 2026-10-27

### Added
- Local Output: play audio on a local output device (#1090)
- Latency: a mixer's latency failure names the inputs behind it (#1073)
- Vision Mixer: report take morphs and per-input media age (`input_media_age_ms`) (#803)

### Fixed
- Latency: bridge appsrcs report the latency they can hold, and repeated bus warnings are gated (#1072)
- WHEP Output: strip the offered profile and level from every viewer's video chain (#896, #899)
- WHEP Output: the appsink processing deadline no longer delays every viewer (#814)
- WHIP: zero the processing deadline on whipclientsink's appsinks (#855)
- MPEG-TS/SRT Input: play the first audio stream of a feed that carries two (#1096)
- MPEG-TS/SRT Input: an absent SRT peer no longer holds the flow (#812)
- Outputs: NDI, DeckLink audio and TAMS start without waiting for data (#934)
- AES67: put a queue right after the input's audiobuffersplit (#1087)
- Video adapt: download D3D12 and D3D11 memory for inputs that cannot take it (#1093)
- Video Encoder: adapt the input memory to what the encoder takes. CUDA reaches `nvh264enc` with no copy, and GL, CUDA, D3D12 or D3D11 memory the encoder cannot take is downloaded first. The block no longer uses `autovideoconvert` (#1111)
- Media Player: share the flow's GL context with the internal pipeline (#1108)
- Media Player: hold typefind back when a stinger clip loads paused (#1076)
- Live Recorder: index each MP4 file so browsers start it at once (#1107)
- API: reading a pad's properties no longer requests the pad (#922)
- macOS: keep the GUI server out of App Nap as well (#921)

### Changed
- Remove dead code (#897)
- Agent tasks: replace the triage/fix protocol with a short triage and review (#1082)
- Dependencies: rustls 0.23.45 (#1017)

### CI
- Tests: share AppState, PipelineManager, the block install harness and bus readers across integration tests (#935, #936, #1083)
- Tests: pin ApiClient request and error behaviour in the frontend (#916)
- Tests: run the GPU vision mixer tests one at a time, and all of Linux CI past a failure (#1095)
- Tests: skip tests that fail only on the CI runners, each with the reason (#1067, #1071, #1078, #1084, #1098, #1106, #1109)

### Documentation
- Correct the pronunciation and explanation of 'Strom' (#1070)

---

## [0.7.1] - 2026-10-12

### Fixed
- Stinger: decode a clip in software when its hardware decoder refuses it, and keep a failed analysis (#1054)
- Local Input: multichannel audio is unpositioned, with explicit surround choices (ASIO 3+ channels) (#1059)
- Headless: run the server on its own thread on Windows and Linux too (#1060)
- Windows: run OpenGL on the discrete GPU on hybrid laptops (#1061)
- WHIP Input: restore the default jitterbuffer latency to 200 ms (#1064)
- Media Player: play HLS with muxed audio and video in passthrough (#1065)
- Probe: a block without inputs gets no Probe button, and the API answers `400 Block '<id>' has no inputs to probe` instead of a 404 (#1065)

### Changed
- Media Player: `decode` now defaults to `true`, as on SRT, EFP and WHIP Input (#1065). **Saved flows:** a Media Player that never set `decode` now decodes. If it feeds an encoded-only output (SRT, RTMP, Recorder), that output refuses raw video and the flow fails to start. Set `decode=false` on the Media Player to keep passthrough.
- WHIP, WHEP: split the block files into input and output modules (#1053)

### CI
- Tests: fix main-red tests on macOS and Windows (glupload format, partial file size, `filesrc` paths), and run the stinger tests one at a time (#1050, #1051)

### Documentation
- Catch up with 0.7.0 (#1052)
- README: repoint the OSC badge to hosted Open Live (#1058)

---

## [0.7.0] - 2026-10-08

### Added
- Vision Mixer: stinger transitions — classic, track matte and mask only — with a clip library, cue and take (#1010)
- Live Recorder: a new recorder block, `builtin.liverecorder`, where a quiet track holds nothing up (#1034)
- Media: download a file from a URL into the media library, and stream uploads with progress (#1043)
- Vision Mixer: change input labels while the flow runs (#1014)

### Fixed
- Vision Mixer: adapt GPU inputs to any pixel format, converting only while needed (#1033)
- Vision Mixer: multiview tally follows a cut on the same frame (#1009)
- Vision Mixer: the PGM compositor no longer waits on the multiview to allocate (CPU) (#1029)
- Vision Mixer: key overlay registries by flow and block id (#1015)
- Vision Mixer: a restarted border frame is due on the mixer's next output, and no border underlay restart holds a source while the flow stops (#1031, #1038)
- WHIP Input: give a POST's session back on every error path (#987)
- WHIP Input: flush a released slot's `appsrc` so a new session gets none of the old one's frames (#1028)
- WHEP player: recover from a brief ICE drop and end the session on an early Disconnect (#1047)
- Media Player: hold typefind until a start from READY has returned (#996)
- Pipeline: drop sink QoS events with `Handled`, not `Drop` (#1011)
- GStreamer: restore a streaming thread's priority when it leaves the flow (#1046)
- Windows: give blocks a media path without the verbatim `\\?\` prefix, so the Recorder can write files (#1045)
- Frontend: draw cables for links without a pad name (#1035)
- Docker: install `gsettings-desktop-schemas` explicitly (#1048)

### Performance
- Vision Mixer: run idle FX slots in passthrough (#1007)
- Vision Mixer: static border underlays, no frame for unconfigured borders (#1005)
- Vision Mixer: stop re-uploading an unchanged overlay, cap meter redraws at 4 fps (#1004)
- Vision Mixer: meter audio without a queue thread or a sink (#1006)
- Mixer: stop bus mixers re-querying latency while a channel is unfed (#1003)

### CI
- Run every macOS/Windows test binary with `--no-fail-fast` (#1016)
- Tests: stop waiting out fixed windows the tests do not need, and stabilise the mixer, vision mixer, recorder and Monitor queue tests (#995, #1000, #1008, #1012, #1018, #1026, #1027, #1039, #1041)

### Documentation
- Catch up with the code, and add `AGENTS.md` (#1019)

---

## [0.7.0-alpha2] - 2026-10-05

### Fixed
- WHIP Input: link a session pad only after its branch is PLAYING (#976)
- WHIP Input: release only a slot the releasing session still holds (#972)
- WHIP Input: judge a seat's audio and video separately (#983)
- WHEP Output: re-adapt the video input when its caps change (#985)
- Media Player: start the internal pipeline on the flow's clock (#984)
- Media Player: stop a burst of jumps and pauses deadlocking the player (#986)
- Mixer: stop group buses stacking the block latency on main (#971)
- Audio Encoder: refuse an out-of-range bitrate instead of panicking (#982)
- Thumbnail: adapt the thumbnail tap to CUDA memory on its tee (#973)
- Docker: keep the CEF cache across a strom-full restart (#979)

### Changed
- Frontend: use the shared `strom-types` API types instead of local copies (#915)
- Build: Rust 1.98.1 and cargo-zigbuild 0.23.4 (#941)

### CI
- Stop compiling the tree three times on macOS/Windows PRs; drop NVML on macOS (#990)
- sccache: probe a write in the preflight, add a concurrency group (#989)
- Pass gstcefsrc build inputs to the shell through env (#980)
- Tests: run the GPU vision mixer GL tests on Linux CI, guard an empty EFP `data_stream_ids`, and stabilise the WHIP watchdog, mixer rewind, DSK and media player bridge tests (#975, #977, #978, #981, #988, #991)

---

## [0.7.0-alpha1] - 2026-10-02

### Added
- HTML Input: a block that renders a web page as a video (and audio) source, with remote control of the page over DevTools (#879)
- Media Player: play live streams, extra tracks and URLs (#945)
- Auth: sign the login cookie so logins survive a restart (#947)

### Changed
- Audio Mixer and Live Audio Router: resample every input to one configurable sample rate, 48 kHz by default (#946)
- GStreamer: decide video input adapters in one place, and write down the block contract (#951)

### Fixed
- WHIP Input: consolidate the fixes from #759, #893, #787, #901 and #943 (#957)
- WHIP Input: judge a session by the media it produces, not what arrives (#756)
- WHIP Input: null a session bin `whipserversrc` removes mid-teardown (#763)
- WHEP Output: unhide player audio controls; expose `Location` cross-origin (#811)
- Vision Mixer: accept CUDA-memory inputs on the GPU backend (#948)
- Vision Mixer: keep an Auto-format input on formats `videocrop` takes (#925)
- Vision Mixer: keep a source's new shape when it changes size (#894)
- GStreamer: keep NVDEC frames on the GPU into a GL input (#952)
- Mixers: stop a late first input rewinding a live aggregator (#895)
- Mixer: stop the monitor bus stacking the block latency (#920)
- Mixer: clamp negative counts and live knee writes (#904)
- Media Player: build file URIs that work on Windows (#959)
- Media Player: drop a buffer with no PTS at the bridge (#961)
- Auth: accept a percent-encoded `?auth_token=` (#908)
- Frontend: fix two request-pad bugs in the graph (#911)

### Performance
- WHEP Output: convert a video input once, not once per viewer (#949)

### Tests
- Make backend unit tests guard real code, replace demonstration tests with guards on the real blocks, and consolidate the integration tests (#905, #907, #909, #910, #912)
- GL: fail instead of skipping when the GPU mixer breaks (#917, #954)
- Stabilise the AES67, live audio router and vision mixer tests, and run the two SRT integration tests on Windows again (#923, #929, #950, #958)

### Documentation
- Make the PR template ask for claims and their evidence (#853)
- Use `--locked` when installing trunk (#940)

---

## [0.6.11] - 2026-09-29

### Added
- Ports: a port pool — reserve port numbers from a Strom-administered set (#852, #890)
- Logging: optional structured event logging and a JSON stdout format (#789)
- GStreamer: give pipeline threads a macOS QoS class so they run on P cores (#723)
- Live Audio Router: output bus headroom and a ceiling (#795)
- Stats: WHIP Input jitterbuffer stats per seat (#793)
- Frontend: show RTP statistics for any block that reports them (#857)
- Clocks: point to the chrony setup script when the clock is poorly disciplined (#888)
- Live Audio Router: warn when an input's negotiated channels differ from its declaration (#889)

### Changed
- Outputs: fail the flow with the block's reason when it refuses an input (#869)
- RTMP Output: refuse H.264 in a profile RTMP receivers reject (#871)
- Video Encoder: default to the codec's 8-bit 4:2:0 profile (#850)

### Fixed
- MPEG-TS/SRT Input: relink an output when the demuxer replaces its pad (#877)
- Pipeline: bound the `set_state(NULL)` join in stop and drop (#874)
- Properties: read enum properties on elements and pads as their nick (#875)
- Live Audio Router: show the bus its consumer's format before input (#881)
- Vision Mixer: reject a PiP zone whose sources exceed its capacity (#808)
- Frontend: show units and a generic heading in the block statistics panel (#882)
- Video Encoder: close out the bitrate overflow panic and the unchecked preset/rate-control properties #821 left, and clamp derived values instead of refusing them (#769, #876)

### Performance
- Video Format: thread the scaling step, so a resize to or from 4K no longer runs on one core (#731)

### CI
- Windows: put GStreamer's DLLs ahead of Git's in the test PATH (#892)
- Stop Static JS Tests re-running on every label event (#858)
- Dependencies: security updates only from Dependabot, monthly otherwise; group cargo patch bumps, excluding GStreamer; drop the unused tower-http `fs` feature (#859, #860, #866, #891)
- Tests: stabilise the mach port, `run_with_deadline` and live audio router tests (#870, #873, #878)

### Documentation
- The output block input convention (#867)
- How quiet draft PRs are handled (#872)

---

## [0.6.10] - 2026-09-22

### Added
- Blocks: WHIP/WHEP — per-block ICE transport policy (#832)
- Monitor: per-thread CPU sampling on macOS via mach `thread_info` (#722)
- Tools: a probe for how a host bridges GPU video memory (#843)

### Fixed
- Device Source: let the capture front negotiate GL memory, so a GLMemory-only `avfvideosrc` no longer stalls macOS camera capture to ~1 fps (#837, #842)
- GStreamer: download GL memory where a consumer cannot take it (#802)
- Vision Mixer: keep per-pixel alpha on keyed pads when `output_format` cannot carry alpha (#748)
- Video Encoder: reject out-of-range client properties instead of panicking (#769, #821)
- Config: map every `STROM_*` environment variable explicitly (#831)
- Docker: pin the patched decklink plugin by digest (#836)

### CI
- Windows: fail the job on a failing first command, and install every plugin (#838)

### Documentation
- Catch up with 0.6.9 — RTMP output, and the MCP server that is gone (#830)
- Agent: make triage and review look for what is already open (#841)

---

## [0.6.9] - 2026-09-16

### Added
- Blocks: `builtin.rtmp_output` — publish a flow to an RTMP endpoint (#827)
- Blocks: `builtin.audioenc`, an audio encoder block (#744)
- Blocks: live audio router on synchronising buses, with per-sample crosspoint fades (#740)
- EFP over SRT: reach EFP's embedded-data channel from a flow, and carry embedded data end to end with per-track stream routing (#700, #778)
- WHIP/WHEP Input: make `drop-on-latency` configurable (#791)

### Changed
- MCP: drop the stdio MCP server and the dead demo script — the HTTP endpoint is the supported transport (#765)
- Flow: warn when a block starts with partially wired inputs (#777)

### Performance
- macOS: let the platform choose its own convert mode, and thread the conversion (#726)

### Fixed
- WHIP: let a rejoining client take over a dead session's slot (#753)
- WHIP: keep a slot's audio format stable across sessions (#758)
- WHIP: detect a dropped ingest sooner and retry with backoff (#754)
- WHIP: stop slots without a publisher holding the pipeline out of PLAYING (#749)
- WHIP: evaluate the inactivity watchdog per poll tick, not per timeout (#752)
- Recorder: end a track that stops so the rest of the recording continues (#757)
- Recorder: lock the `ts_passthrough` multifilesink until its input carries data (#824)
- Recorder: stop an input with no data holding the pipeline out of PLAYING (#750)
- RTP: disable header extension aggregation on every depayloader (#721)
- Vision Mixer: stop overlay timer threads on every teardown path (#784)
- Vision Mixer: join overlay timer threads before the process exits (#746)
- Compositor editor: undo the optimistic take swap when the request fails (#807)
- Compositor: honour `force_live` on the CPU mixer path (#745)
- Bus: remove exactly as many bus signal watches as were added (#788)
- Pipeline: check property values against the spec instead of panicking (#724)
- API: stop discarding links written with a bare element id (#725)
- MCP: make the HTTP endpoint usable and correct, with tests (#766)
- Version: report Kubernetes pods as containerised (#816)
- macOS: keep the headless server out of App Nap (#735)
- CEF: give it a per-instance cache directory on native runs (#671)
- Build: accept git provenance as Docker build args (#800)

### CI
- Build macOS and Windows on main, and on labelled pull requests (#768)
- Run the frontend's own tests (#826)
- Stop the FX wipe test failing on a slow runner (#825)
- Serialize `test_from_figment_cli_args_override` (#760)

### Documentation
- Vision Mixer: producer switching guide for the HTTP API (#798)
- Hardware requirements and sizing doc (WIP) (#736)
- Note publishing to YouTube Live and Twitch as an idea (#776)
- WHIP: drop the stale `=true` from the `drop-on-latency` comment (#829)
- Agent: move role, budget, priority order and review reasoning into the repo, and tighten the PR and onward-message rules (#751, #761, #773, #774, #775, #779, #780, #781, #801)

### Dependencies
- Bump cairo-rs, rust-embed, sysinfo, serial_test, mdns-sd, thiserror and libc (#696, #698, #732, #734, #818, #819, #820)

---

## [0.6.8] - 2026-09-01

### Fixed
- Env: a set-but-empty Strom variable means unset, not empty (#738)

### Documentation
- Agent: move the review-bot protocol into the repo, with two checks in code (#728)
- Agent: scope `class=` to fix markers, so its absence stops being a finding (#730)

---

## [0.6.7] - 2026-08-27

### Added
- AES67 Output: expose the RTP payload type as a block property (#677)
- WHIP/WHEP: expose `do-retransmission` as a block property (#663)
- WHIP: add a `jitterbuffer_latency_ms` property to prevent stalls on session start (#665)

### Fixed
- State: one teardown path for every way a flow goes away (#715)
- WHIP: stop a session's inactivity watchdog when the session ends (#720)
- WHIP: ask the publisher for a keyframe when video does not start (#693)
- WebRTC: refuse to build WHIP/WHEP blocks when ICE is unavailable (#689)
- WHEP: download GL-memory video before it reaches `whepserversink` (#687)
- WHEP: quieten and escape the unregistered-endpoint log lines (#713)
- MPEG-TS over SRT: stop `srtsink` replaying a stale PAT/PMT to every caller (#712)
- Pipeline: fail `start()` when the pipeline cannot reach PLAYING (#705)
- Recorder: request `splitmuxsink` pads for connected tracks only (#676)
- Recorder: add a queue per leg between parser and `splitmuxsink` (#675)
- API: return a JSON 404 for unmatched `/api/*` paths (#692, #695)
- API: honour the client-supplied flow id on `POST /api/flows` (#681)
- macOS: run a Cocoa run loop in headless mode so CEF can initialise (#669)
- macOS: install libnice-gstreamer so `webrtcbin` has ICE (#686)
- Frontend: pin ambiguous float literals to f32 for the new rustc lint (#664)
- Scripts: make the pre-commit hook match the checks CI actually runs (#718)

### CI
- Run the tests that were silently skipping, and make platform builds selectable (#678)
- macOS: raise the job timeout from 30 to 45 minutes (#688)

### Documentation
- Correct the X11/Docker-only claim for HTML rendering on macOS (#670)

### Dependencies
- Bump gstreamer and gstreamer-video to 0.25.3 together, plus gst-plugin-rtp, eframe, gio, bcrypt, uuid, http-body-util and quinn-proto (#657, #658, #659, #660, #662, #697, #699, #704)

---

## [0.6.6] - 2026-06-26

### Added
- TAMS Output block with OSC PAT/SAT authentication (#647)

### CI
- Make the sccache cache non-blocking via a backend preflight (#654)
- Point the sccache cache at the olivedev MinIO instance (#653)

### Documentation
- Document the 0.6.3–0.6.5 releases (#641)

### Dependencies
- Bump uuid, thread-priority, rustls, time, sysinfo, chrono, tower-http and egui_extras (#642, #643, #644, #645, #646, #648, #649, #650, #651, #652)

---

## [0.6.5] - 2026-06-12

### Added
- Vision Mixer: ColorCorrect look — primary correction (brightness, contrast, gamma, saturation) plus white balance (temperature, tint) and hue rotation, computed in YCbCr; a strict superset of `glcolorbalance` for camera matching. Neutral at every default, so an untouched correction is an identity pass. (#639)
- Vision Mixer: swappable multiview PVW/PGM positions via the `swap_pvw_pgm` block property (#637)

### Changed
- Vision Mixer: dithered looks — ~1 LSB TPDF dither on color-correct, blur, duotone and thermal to kill 8-bit banding; 24-tap Vogel-spiral blur with aspect-corrected circular bokeh; fixed-raster CRT scanlines and aperture grille; blur radius cap raised to 40 px (#639)
- Vision Mixer: FX look parameters laid out in a 4-column grid (#639)

### Fixed
- Vision Mixer: glitch, roll and punch transitions left driver-dependent residual artifacts after completion — transition envelopes now settle to an exact identity pass (#639)
- Frontend: keep `wgpu` out of the WASM build after the eframe 0.34.2 default-feature regression (#639)

### Documentation
- README: link to the hosted Open Live platform (#638)

---

## [0.6.4] - 2026-06-08

### Fixed
- Vision Mixer: shader FX time-precision freeze over long uptime, heart wipe pop, real TV roll (#636)
- Video encoder: tame VideoToolbox burst behavior (#635)
- Vision Mixer: FX shader crash on macOS core-profile GL (#634)
- Pipeline: skip missing pad properties instead of panicking (#633)

---

## [0.6.3] - 2026-06-05

### Fixed
- Video encoder: cap VBR excursions and bound frame sizes via VBV (#631)
- Server: harden the HTTP(S) accept path against fd exhaustion (#630)
- WHEP: re-enable RTX retransmission, keep FEC disabled (#629)

### Documentation
- Add 0.6.1 and 0.6.2 release notes (#628)

---

## [0.6.2] - 2026-06-05

### Added
- Vision Mixer: shader FX engine (GPU) — custom-GLSL looks, wipe transitions, and master FX takes (#626)
  - 14 parameterized looks (chroma key, blur, pixelate, vignette, VHS, CRT, thermal, …) per input or on the PGM master
  - 19 shader wipes and 11 master-FX takes; operator UI tiers production staples up front with novelty effects behind a MORE toggle
  - Master look and FX takes run on independent PGM slots — a take never evicts the look
  - Self-animating shaders (time uniform from buffer PTS): frame-accurate with zero per-frame CPU
- Vision Mixer: zone borders as compositor underlay pads, per-PiP layout presets (#625)
- Vision Mixer: per-source crop/zoom (punch-in) for PiP compositions (#622)
- Devices: show exposing API prefix in device picker and sort the list (#614)

### Changed
- Pipeline: split `effects.rs` into focused sub-modules (#624)

### Fixed
- Vision mixer: aspect-aware wipe orientation, per-branch PTS latching for SRT sources, destination-flash kill at wipe start (#626)
- Vision mixer: slide/push geometry for mixed aspect ratios (#625)
- Video encoder: decouple VideoToolbox realtime from quality, wire rate-control + keyframe duration (#612)
- Tests: vision mixer FX tests skip without a working GL context, event-driven sampling (#627)

### CI
- Route sccache through self-hosted MinIO (S3) cache, build without sccache when credentials are unavailable (#611, #623)
- Trim GHA cache footprint and split rust-cache keys; bump actions to Node 24 runtimes (#615, #613, #616)

### Dependencies
- Bump uuid (#621), serial_test (#620), egui (#619), sysinfo (#618), socket2 (#617)

---

## [0.6.1] - 2026-06-02

### Added
- Setup: non-interactive NVIDIA driver install via REBOOT env var (#608)

### Fixed
- Sources: deinterlace interlaced SRT/EFP inputs for the GL vision mixer (#606)
- Vision mixer UX: pixel zone editor, snap feedback, honest bus tally (#603)
- Clocks: restore PTP statistics panel hidden behind domain list (#610)
- QoS: drop upstream QoS events at sink source to stop a GstEvent leak (#609)

### Documentation
- Open Live setup guide for a local Strom instance (#604)
- Documentation overhaul — Open Live, archive, slimmer README, AI authorship (#605)
- Correct changelog release dates to match git tags (#607)

---

## [0.6.0] - 2026-05-28

### Added
- Vision Mixer: Picture-in-Picture sources with zones, FIFO + morph transitions (#578)
- Audio Mixer: Monitor bus with parallel PFL/AFL, collapsing property panel, and scaled max channel counts (#570)
- Audio Mixer: AFL on every aux master and group bus (#594)
- Audio Mixer: pre-fader channel level meter taps (#592)
- Audio Mixer: derive monitor source gates from PFL/AFL writes (#588)
- Block-properties API endpoint with persist semantics for transient state (#579)
- Per-property `ramp_ms` overrides on block PATCH (#600)

### Changed
- Migrate legacy WHEP `mode` to explicit track counts on flow load (#587)
- Drop unused agua-gst watermark plugin (#595)

### Fixed
- Vision mixer: render overlay VU meters with 4-zone sectors (#590)
- Vision mixer: lift morphing pad when a higher-z incoming source is inside `morph_start` (#583)
- SRT: don't synthesize a phantom caller on an idle listener (#585)
- Properties: coerce int/uint values for `gdouble`/`gfloat` properties (#586)
- Build: isolate the WASM target dir to avoid a cargo lock deadlock (#591)
- Tests: shrink the volume-ramp buffer size to stabilise mid-fade samples (#581)

### CI
- Raise the Check (Linux) timeout from 15 to 25 minutes (#584)

### Performance
- Skip absent elements in block property read-back (#601)

### Documentation
- Add an operator-facing Vision Mixer user guide (#593)

### Dependencies
- Bump reqwest (#597), garde (#596), serde_json (#598), mdns-sd (#599), gstreamer-controller (#574), tower-http (#575), egui_extras (#576), gst-plugin-webrtc (#573), rand (#572), mdns-sd (#577)
- `cargo update` patch bumps across the tree (#580)

---

## [0.5.1] - 2026-05-13

### Fixed
- Video encoder: replace `auto` profile with a `none` default and expand the codec profile enum (#569)
- Audio: bump default mute anti-click ramp from 10ms to 30ms (#568)

---

## [0.5.0] - 2026-05-12

### Added
- Local Input block — cross-platform USB/built-in capture with device picker (#563)
- Time Offset block for live PTS shifting; surface `offset_ms` on the property read path (#555, #565)
- SRT statistics for inputs and outputs; expose resilience knobs on inputs (#564, #553)
- Multi-audio + multi-video WHEP Output, replacing `mode` with explicit track counts (#556)
- Audio Mixer: smooth volume/mute via GstController (anti-zipper, anti-click) and honor `ramp_ms` on mute toggles with a cancel-guard (#539, #540)
- Patched DeckLink plugin with synchronized capture group support (#554)
- chrony NTP install script and runbook (#547)
- DeckLink Input: expose `video-format` and `drop-no-signal-frames`; EFP over SRT: apply the Opus defaults and scale bitrate by channel count; DeckLink probe tooling (#541)

### Changed
- Merge per-media DeckLink blocks into a single Input/Output block (#546)
- Unify SRT property order and share defaults across blocks (#553)
- Vision mixer: default `gl_download` to false (#548)
- Move the Debug Graph button next to Save in the toolbar (#538)
- Audio Mixer: use UInt type for channel/aux/group count properties (#537)

### Fixed
- WHEP: align encoder profile and SDP fmtp with WebRTC decoder expectations (#566)
- Video encoder: vp9enc bitrate unit and realtime knobs (#562)
- Vision mixer: enforce framerate on PGM/MV outputs in GL passthrough (#549)
- Vision mixer: use GPU-aware videoconvert in the CPU pipeline (#534)
- NVIDIA setup: apply cgroupfs + dev-char workarounds for the NVML cgroup-reload bug (#536)
- Buffer age: show external pad label instead of internal "sink" (#535)

### CI
- Cache and verify the Zig tarball, switch to a mirror, install cargo-zigbuild from a prebuilt binary (#550)

### Documentation
- chrony NTP sync quality notes and a generic `[CLIENT]` log tag (#533)

### Dependencies
- Bump sysinfo (#559), tower-http (#561), gst-plugin-inter (#560), gst-plugin-audiofx (#558), gstreamer-app (#557), utoipa (#542), egui (#545), tokio (#544), rustls (#543)

---

## [0.4.12] - 2026-04-30

### Added
- TAI and real NTP clocks, direct media timing opt-in, and a System Clock page (#520)
- System clock health badge with per-row tooltips (#532)
- Opt-in CEF GPU rendering via `STROM_CEF_GPU=1` (#522)
- Enable the EFP feature for macOS release builds (#531)

### Fixed
- Leak fixes: stop the pipeline on delete and clean up the overlay renderer (#530)
- Frontend: avoid an `Instant` underflow panic on WASM startup (#521)

### Dependencies
- Bump gst-plugin-efp to 0.3.0 (#523), rustls (#526), clap (#527), libc (#528), reqwest (#529), rustls-webpki (#524), mdns-sd (#519), tokio (#518), axum (#517), tracing-appender (#516), uuid (#515)

---

## [0.4.11] - 2026-04-20

### Added
- Vision mixer: per-input VU meters on the multiview overlay (#511)
- EFP: cross-source sync via `normalize_segment` plus a preroll fix (#510)

### Changed
- Bump CEF to 144.0.21 and align the strom-full `GSTCEFSRC_VERSION` (#509)
- LD_PRELOAD mallinfo shim to fix the MemoryInfra SIGILL crash; restore CEF 144 (#508)
- Lower the client ICE gathering timeout from 2s to 1s (#512)

### Fixed
- Unblock preroll on mpegtssrt output (`async=false`) (#504)
- CEF: interim gstcefsrc downgrades to work around the MemoryInfra SIGILL, superseded by the shim in #508 (#505, #506, #507)

### Dependencies
- Bump rustls-webpki to 0.103.12 (#514)

---

## [0.4.10] - 2026-04-17

### Added
- Runtime log level control via REST API and the info page (#494)
- Debug logging for flow API request bodies (#493)

### Fixed
- Vision mixer: A/V sync and multiview latency; eliminate overlay lag (#502, #499)
- Add buffer limits to appsrc elements to prevent unbounded memory growth (#500)
- Align static `external_pads` with computed defaults (#492)
- Filter vision mixer control UI events by both `flow_id` and `block_id` (#501)

### Dependencies
- Bump rustls (#496), libc (#495), tokio (#497)

---

## [0.4.9] - 2026-04-13

### Fixed
- Use mixer stream-time for transition and FTB keyframes (#490)
- Change vision mixer `num_inputs` from enum to uint (#488)
- Use a unique session cookie name per port to prevent collisions (#489)

### CI
- Add a manual workflow to trigger the OSC fork sync (#487)

---

## [0.4.8] - 2026-04-13

### Added
- Isolate the media player in an internal pipeline with clocksync; add seek throttle and jump buttons (#484)

### Fixed
- Resolve passthrough audio not flowing in the media player bridge (#486)
- Add peer address to connection logs and fix the audiogain f32 type (#485)
- Skip the GL compositor when only Mesa software rendering is available (#482)
- Frontend: surface probe activation errors in the UI, show the login form on 401, make the flow properties window movable, and refresh session expiry on activity (#483)

---

## [0.4.7] - 2026-04-08

### Added
- Framerate and GL passthrough properties on the vision mixer (#481)

### Fixed
- Use `start-time-selection=zero` for vision mixer compositors (#480)

---

## [0.4.6] - 2026-04-07

### Added
- Ephemeral flows and accept a full Flow object on the create API (#479)
- `GET` multiview-endpoint API, used by the vision mixer page (#476)

### Changed
- Move the OpenAPI spec to the repo root and rename the snapshot test
- Bump CI actions to Node.js 24 (checkout v5, action-gh-release v2)

### Fixed
- Name validation on the create_flow endpoint (#479)
- Restore the glow renderer for WASM and fix renderer detection (#478)
- Render the status bar before page content for correct panel ordering (#478)
- Reject duplicate WHIP/WHEP endpoint IDs and trim endpoint strings (#476)

---

## [0.4.5] - 2026-04-07

### Added
- Vision mixer output pixel format property (#471)
- Diagnostic pad probes for WHEP input blocks
- OpenAPI discriminator hints for tagged enum schemas (#474)

### Changed
- Upgrade the egui ecosystem from 0.33 to 0.34 (#473)
- Extract the shared pixel format list to strom-types
- Stop tracking docker-compose.yml and gitignore it

### Fixed
- Work around a GStreamer jitterbuffer stall after a mute gap; set `drop-on-latency=true` on WHIP and AES67 inputs (#472)
- GPU vision mixer output chain and OpenAPI registration

### Dependencies
- cargo update (tokio 1.51, hyper 1.9, wasm-bindgen); bump gloo-net (#469), gloo-timers (#468), uuid (#466)

---

## [0.4.3] - 2026-03-30

### Added
- Vision Mixer block with a PVW/PGM workflow and web control UI: CUT/AUTO transitions, DSK overlays, fade-to-black (FTB), multiview output, background source, and multi-source groups (#463)
- Audio Gain block with live property updates (#464)
- Generic live property flag on `ExposedProperty`

### Fixed
- Break circular GObject references that leaked pipelines and sockets (#465)
- Vision mixer: resolution scaling, DSK/FTB state sync, transition cleanup, GPU BGRA conversion, and latency fixes
- Correct the Fedora libnice package name and remove `-dev`/`-devel` packages from install.sh

### Documentation
- Add a CLAUDE.md rule for GStreamer object references in closures
- Add libcairo2-dev to the build-from-source prerequisites

---

## [0.4.2] - 2026-03-26

### Fixed
- CEF: replace the non-existent `disable-background-tracing` flag with working flags (#461)
- Preserve legend label and edge caps in debug graph DOT output (#459)
- Frontend: graph editor and flow list improvements, prevent double-click flicker, and preserve the selected link index on detach
- Use `rsplit_once` for namespaced block element IDs in detach

### Dependencies
- Bump tokio-tungstenite (#457)

---

## [0.4.1] - 2026-03-23

### Fixed
- Harden DOT graph generation for complex pipelines (#453)
- Set `min-upstream-latency` on liveadder and revert dropout overrides (#456)
- Set `max-dropout-time` on rtpbin instead of rtpjitterbuffer (#455)
- Disable jitterbuffer dropout detection for WHEP input (#454)

---

## [0.4.0] - 2026-03-23

### Added
- Complete OpenAPI contract: full coverage with a snapshot test, runtime validation and structured JSON errors on all endpoints, and oasdiff CI (#432)
- Automatic buffer age monitoring with probe UI improvements (#439)
- GL renderer probe from GStreamer's GL context (#440)
- Reusable thumbnail tap module and standalone thumbnail block; default thumbnails bumped to 320x180 (#445)
- Configurable max video bitrate per WHIP Input block (#448)
- Per-slot WHIP input model with auto-cleanup and A/V sync; isolated pipeline per WHIP session (#450)
- Truncate long property values in debug graph DOT labels (#449)
- Smart CPU affinity with an AffinityManager and cgroup-aware core detection (#431)

### Changed
- Move 21 API-visible types from the backend to strom-types
- Replace `flow.state` with a `running` bool and `gst_state`
- Remove unnecessary queue property overrides, using GStreamer defaults (#438)
- Correct the EFP acronym to Elastic Frame Protocol (#430)
- Default CPU affinity to Off, with an icon shown when overridden

### Fixed
- Use weak pipeline refs in probe closures and clean up before `set_state(Null)`
- Move buffer age broadcasting and webrtc stats off the GStreamer hot path
- Detach the webrtc stats timeout thread to avoid 500ms×N blocking
- Pin flows to physical cores instead of single hyperthreads
- Treat Paused pipelines as active

### Security
- Update aws-lc-sys to 0.39.0 to resolve 2 high-severity vulnerabilities

### Dependencies
- Update all dependencies to latest compatible versions; bump rustls-webpki (#451), tempfile (#437), clap (#436), tokio (#435), mdns-sd (#434), sysinfo (#433)

---

## [0.3.26] - 2026-03-12

### Added
- EFP/SRT input and output blocks (Elastic Frame Protocol over SRT), gated behind a cargo feature flag (#421)
- EFP mux/demux GStreamer plugin integration

### Changed
- Add dbus and avahi-daemon to the Docker images for NDI discovery (#427)
- Bump efp to v0.2.5 to fix a GCC 15 build failure; bump gst-plugin-efp to v0.2.3
- Document the EFP feature flag and build dependencies in the README

### Fixed
- Disable Chromium background tracing to prevent the MemoryInfra SIGILL crash
- Fix CEF GPU isolation in strom-full to prevent SharedImageManager crashes (#414)
- Sort the WHEP streams page endpoints in natural numeric order (#426)
- Move the SDP copy button above the SDP text in AES67 Output (#425)
- Order video pads before audio pads in WHEP Output and WHIP Input (#424)
- Use eframe's glow re-export instead of a direct dependency (#420)

### Dependencies
- Bump quinn-proto (#423), uuid (#419), bcrypt (#417), socket2 (#416), libc (#415)

---

## [0.3.25] - 2026-03-09

### Added
- Recorder block for writing audio/video streams to file with splitmuxsink (#411)
  - Configurable output path, segment duration, and max file size
  - Recording duration counter and auto-stop after configurable duration
  - Download button for current recording file in properties panel
- Audio Analyzer block with real-time waveform and vectorscope visualization (#410)
  - Full analyzer view with zoom sliders and legends via egui_plot
  - Base64-encoded WebSocket transport to reduce throughput
- EBU R128 Loudness Meter block with reset button (#406)
- Spectrum Analyzer block (`builtin.spectrum`) (#405)

### Changed
- Replace all emoji/unicode buttons with Phosphor icons throughout the UI (#404)
- Limit macOS and Windows CI builds to manual trigger only (#408)

### Fixed
- Media player file path resolution to use configured `data_dir` media path (#412)
  - Backend injects `_media_path` as block property (canonicalized at expansion time)
  - Frontend stores playlist paths relative to media root instead of hardcoded `./media/`
  - Legacy `./media/` prefix stripped for backward compatibility
- Fix negative `num_audio_tracks` in `get_external_pads` (#411)

### Security
- Update aws-lc-rs/aws-lc-sys to fix 3 high-severity vulnerabilities (#407)

### Dependencies
- Bump gstreamer from 0.25.0 to 0.25.1 (#402)
- Bump gst-plugin-rtp from 0.15.0 to 0.15.1 (#399)
- Bump rustls from 0.23.36 to 0.23.37 (#400)
- Bump mdns-sd from 0.18.0 to 0.18.1 (#403)
- Bump wasm-bindgen-futures from 0.4.62 to 0.4.64 (#401)

---

## [0.3.24] - 2026-03-02

### Added
- MPEG-TS/SRT Input block for receiving and demuxing SRT streams (#391)
- Display custom names on element and block nodes (#393)

### Changed
- Standardize port labels to short form V0/A0 across all blocks (#395)
- Limit DeviceMonitor to Source/Network only (#392)
- Increase Windows CI/release build timeout to 45 minutes (#397)
- Simplify release notes to use auto-generated changelog (#390)

### Fixed
- Prevent audio meter block height jump for 1-2 channels (#394)

---

## [0.3.23] - 2026-02-24

### Added
- Agua watermark plugin support (#387)
- QR codes for WHIP/WHEP mobile access (#386)
- Interactive overlay for UI testing (#383)

### Changed
- Upgrade GStreamer bindings to stable releases (#385, #387)
- Bump agua-gst to v0.2.4 (#389)
- Clean dead code and consolidate shared types in strom-types (#380)

### Fixed
- Replace deprecated screen_rect() with content_rect() (#384)
- Various small fixes (#382)

---

## [0.3.22] - 2026-02-19

### Added
- Audio Mixer block with full channel strip processing (#365)
  - Per-channel gate, compressor, parametric EQ, and high-pass filter
  - Multi-row layout with pan knobs and dB-aligned faders
  - LCD-style value displays and editable channel labels
  - PFL/AFL solo mode, aux sends, and subgroup routing
  - Input gain and main bus processing chain
  - Rust DSP backend (lsp-plugins-rs) as alternative to LV2
  - Force-live mode, configurable latency, and output tees
  - Bus selection, save/reset, and per-section reset buttons
  - 38 unit and integration tests
- WHEP Player: Real audio level meter replacing CSS animation (#376)
- Frontend: Rename WHEP Players tab to WHIP/WHEP and add ingest link (#376)
- WHEP: Configurable jitterbuffer latency (#366)

### Changed
- Update GStreamer bindings to 0.25.0-alpha.2 (#362)
- Refactor: Split app.rs (7172 lines) into focused modules (#372)
- Refactor: Split pipeline.rs into focused sub-modules (#373)
- Refactor: Split graph.rs, compositor_editor.rs, api.rs into focused modules (#375)
- Refactor: Split mixer.rs into directory module (#365)
- Centralize mixer defaults in strom-types (#365)

### Fixed
- WHEP: Encode server-provided endpoint path in player URL (#376)
- WHEP: URL-encode endpoint IDs in streams page URLs (#376)
- WHEP: Route audio through video element for A+V streams (#376)
- WHEP: Start audio muted to comply with browser autoplay policy (#376)
- WHEP: Fix ice-transport-policy crash (#366)
- Mixer: Various fixes for HPF, faders, knobs, and plugin properties (#365)
- GUI: Use wgpu renderer on macOS to avoid OpenGL conflict (#361)
- Protect Swagger UI with auth (#360)

---

## [0.3.21] - 2026-02-11

### Fixed
- Resolution live-change and preserve pre-built WASM in Docker (#358)

---

## [0.3.20] - 2026-02-11

### Added
- WHIP Input block for browser/encoder ingest (#350)
- Backend: Placeholder page when WASM frontend is not built (#341)

### Changed
- Remove VP8 from offered video codecs in WHEP (#346)

### Fixed
- Auth: Disable Secure flag on session cookie for HTTP access (#356)
- Video encoder: Correct vtenc bitrate unit and remove conflicting quality (#348)
- WHEP: Strip H.264 profile-level-id from webrtcsink capsfilters (#347)
- WHEP: Strip opus stereo fmtp params to fix audio-only timeout (#345)
- WHEP: Correct default stream mode to video-only and fix audio+video port creation (#343)
- Installer: Create install directory if it doesn't exist (#342)

---

## [0.3.19] - 2026-02-06

### Added
- WHEP Player: Debug mode toggle for ICE/TURN logging (#331)
- WHEP Player: Persist debug mode setting across reloads (#338)
- Backend: Configurable ICE transport policy (#332)
- Backend: Configurable CORS allowed origins (#330)

### Fixed
- Frontend: Clear stale WebRTC stats when peers disconnect or flows stop (#339)
- Docker: Clear stale CEF cache on container start (#337)

---

## [0.3.18] - 2026-02-02

### Added
- Frontend: Debug console button in footer (#320)
- OpenAPI documentation for API endpoints (#319)
- Open source community standards documentation (#318)

### Fixed
- gstcefsrc: Only use x86-64-v3 on amd64 architecture (#323)
- gstcefsrc: Target x86-64-v3 and bump CEF to 144.0.12 (#321)
- AES67: Make rtcp-mode property optional for older GStreamer (#317)

---

## [0.3.17] - 2026-01-30

### Changed
- Consolidate CI jobs and add cross-platform tests (#311)

### Fixed
- WHIP: Handle incoming RTP from SMB to prevent not-linked errors (#315)
- Frontend: Add clipboard fallback for insecure HTTP contexts (#313)
- Remove emojis from log statements (#312)

---

## [0.3.16] - 2026-01-29

### Fixed
- Resolve build warnings and increase macOS CI timeout (#308)

---

## [0.3.15] - 2026-01-29

### Added
- Audio Latency measurement block using GStreamer audiolatency element (#299)
- Audio Router block for flexible channel routing and remapping (#298)
- Thread monitoring with per-thread CPU usage tracking (#300)
- Claude theme for UI (#294)
- Reconnect Now button on connection splash screen (#293)

### Changed
- Reduce compositor auto-select log level to debug (#301)

### Fixed
- AES67: Dynamic channel-mask override for multi-channel audio (#297)
- AES67 channel-mask handling and improved RTP stats display (#295)
- Theme contrast issues (#294)

---

## [0.3.14] - 2026-01-26

### Added
- WebRTC stats for WHEP Output blocks (#281)
- Double-click WHEP Output block to open player (#280)
- Compositor: Live View mode with scene transitions and thumbnails (#275)
- Generic device discovery using GStreamer DeviceMonitor (#268)
- Double-click on AES67/NDI Input blocks to open stream/source picker (#268)
- Windows development setup documentation in README (#273)

### Changed
- Update CEF to 144.0.11 (Chromium 144 stable) (#279)
- Optimize stats polling to only fetch for selected flow (#277)
- Remove deprecated OpenGL Compositor block (#274)

### Fixed
- Move system stats collection to background thread (#283)
- Filter WebRTC stats by block_id (#278)
- Reduce WHEP output log verbosity (#276)
- Windows dev setup scripts for pkg-config and GStreamer 1.26 (#269, #271, #272)
- Prevent AccessKit crash on Windows when selecting flows (#266)

---

## [0.3.13] - 2026-01-22

### Added
- Compositor: improved layout editor with persistence (#262)
- Zoom-to-fit and reset view in graph editor (#261)
- HTML overlay support via `strom-full` Docker image with CEF/gstcefsrc (#254)
- HTML rendering documentation with example flows (#257, #259)
- gstcefsrc build workflow for CI (#253)

### Changed
- Improved AES67 SDP generation and QoS settings (#252)

### Fixed
- CEF resource symlinks for strom-full Docker image (#256)
- Build gstcefsrc for Ubuntu 25.10 and fix CEF runtime (#255)

---

## [0.3.12] - 2026-01-20

### Added
- QoS DSCP marking for AES67 output (#249)

### Changed
- Update GStreamer to 1.26.10 in installers and CI (#239)
- Remove GStreamer version pinning from Dockerfile (#240)

### Fixed
- Use `use_clock()` to force PTP clock on pipeline (#250)
- VA-API encoder improvements (#242)
- Remove emojis from backend log output (#238)

---

## [0.3.11] - 2026-01-19

### Added
- Windows MSI installer with bundled GStreamer and Graphviz (#230)
- Include GStreamer libexec in Windows installer (#234)
- New Strom icon with platform-specific sizes (#234)
- PWA manifest for iOS standalone mode (#228)
- Mobile debug console with filter controls (#228)
- Panel toggles, zoom controls, and pinch-to-zoom for iOS (#228)
- Compact system monitor widget for top bar (#228)
- Links page redesign with tabs and SRT stream support (#228)

### Fixed
- Respect GST_PLUGIN_FEATURE_RANK in video encoder selection (#237)
- Force dark theme on WASM startup (#228)
- Theme-aware colors and UI defaults (#228)
- Relay Link headers in WHEP proxy for ICE server configuration (#228)
- Improve VLC playlist functionality (#228)

---

## [0.3.10] - 2026-01-15

### Fixed
- Normalize ICE server URLs for GStreamer and browser compatibility (#225)
- Use gst-launch-1.0.exe on Windows for CUDA interop test (#224)

---

## [0.3.9] - 2026-01-15

### Added
- Server-wide ICE server configuration for STUN/TURN support (#220)
- Open Web GUI button in native application (#221)

### Fixed
- Compositor sizing dropdown selection (#221)
- Default is-live=true for videotestsrc and audiotestsrc (#222)

---

## [0.3.8] - 2026-01-14

### Added
- Runtime GPU interop detection for headless Docker support (#215)
- WHEP Output block with video support, proxy system, and built-in player pages (#210)
- Dynamic video codec detection for WHEP output
- H.264 profile matching workarounds for pre-encoded video WebRTC streaming
- Links page in frontend for quick access to WHEP player URLs
- Display host address in WHEP page headers and titles
- Blackmagic DeckLink setup documentation (#217)

### Fixed
- Disable FEC and RTX in WHEP output to prevent bandwidth doubling (#216)
- Use autovideoconvert for GPU-accelerated color conversion (#208)
- Show audio indicator for all streams with audio in WHEP player
- Restore audio transceiver in WHEP player

---

## [0.3.7] - 2026-01-02

### Changed
- Use native ARM64 runners for Docker builds (#205)
- Use cargo-zigbuild on native ARM64 for older glibc targeting (#201-204)

---

## [0.3.6] - 2026-01-02

### Added
- NDI video and audio input/output blocks with mode enum and dynamic pads (#139)
- MCP Streamable HTTP transport for AI assistant integration (#190)
- NDI installation and testing scripts

### Changed
- Reorganize setup scripts into common folder structure

### Fixed
- Remove Windows-incompatible echo hook from Trunk.toml (#189)
- Make NDI SDK license acceptance manual
- Hide NDI blocks from palette when plugins unavailable
- Various ARM64 cross-compilation fixes (#195-200)

---

## [0.3.5] - 2025-12-29

### Added
- mDNS/RAVENNA discovery support for AES67 streams (#182)

### Fixed
- Skip installing GStreamer/Graphviz if already present (#176)

---

## [0.3.4] - 2025-12-19

### Added
- Auto-reload frontend when backend is rebuilt (#174)
- Uptime tracking for process, system, and flows (#172)

### Fixed
- Use 127.0.0.1 instead of localhost for VLC playlists (#173)
- Add glcolorconvert to GPU compositor pipelines (#171)
- Add STROM_MEDIA_PATH env var and fix default media path (#170)

---

## [0.3.2] - 2025-12-18

### Added
- Signal handling for graceful shutdown (#167)
- VLC playlist button for easy stream playback (#167)

### Fixed
- Only apply nvcodec fix for amd64 architecture (#165)
- Miscellaneous fixes and documentation updates (#163-166)

---

## [0.3.0] - 2025-12-17

### Added
- V4L2 encoder support for Raspberry Pi hardware encoding (#115)
- Resolution dropdown with common presets (#116)

### Fixed
- gst-launch import link parsing (#117)

---

## [0.2.9] - 2025-12-04

### Added
- Real-time PTP clock statistics with inline graphs (#109)
- AES67 improvements: PTP clock in SDP and network interface selector (#112)

### Fixed
- Remove OpenSSL dependency, use rustls everywhere (#111)
- Use rustls instead of native-tls in MCP server (#114)
- Add RUSTFLAGS for zigbuild and Strawberry Perl for Windows CI (#108)
- Download GStreamer directly from freedesktop.org for Windows CI (#107)

---

## [0.2.8] - 2025-12-03

### Added
- Blackmagic DeckLink SDI/HDMI block support (#99)
- Visual compositor layout editor (MVP/POC) (#104)

### Fixed
- Pin Windows GStreamer to 1.24.13 in CI workflows (#105)
- Add libssl-dev to CI and release workflows (#103)

---

## [0.2.7] - 2025-12-03

### Added
- OpenGL video compositor block (`glvideomixer`) (#98)
- MPEG-TS/SRT output block with dynamic pads architecture
- Improved video encoder for low-latency streaming (#96)
- MPEG-TS codec validation and documentation
- QoS monitoring for streaming pipelines
- Dynamic block pads architecture for computed external pads

### Changed
- Improved logging with file output and reduced verbosity (#100)

### Fixed
- Disable sync/QoS in MPEG-TS/SRT output for transcoding pipelines (#97)
- SRT crash during auto-restart on server startup
- Proper H.264 stream formatting and MPEG-TS timing for SRT output
- Block pad alignment and link validation
- Codec parser and keyframe generation in video encoder

### Documentation
- WSL2-specific segfault debugging guide (#101)
- Updated documentation to reflect current codebase state (#95)

---

## [0.2.6] - 2025-12-01

### Added
- One-liner install script with GStreamer and Graphviz support (#83)
- Interactive configuration menu for installation
- Static OpenSSL linking for Ubuntu 20.04+ compatibility (#91)

### Changed
- Use Zig for glibc-targeted Linux builds in CI

### Fixed
- Auto-detect piped stdin and enable automated mode
- Set DEBIAN_FRONTEND=noninteractive for apt-get commands
- Redirect all log output to stderr for command substitution
- Use /dev/tty for interactive input to support piped execution
- Root user support in install script

### Legal
- Add MIT and Apache-2.0 license files (#93)

---

## [0.2.5] - 2025-11-30

### Added
- Real-time CPU, memory, and GPU monitoring in topbar (#70)
- Video Encoder block with automatic hardware acceleration detection (#68)
- Audio Format and Video Format blocks with enum label support (#66)
- Hierarchical configuration file support (#67)
- gst-launch-1.0 import/export support (#78)
- ARM64 cross-compilation support (#79)
- Dependabot for automated dependency updates (#72)

---

## [0.2.4] - 2025-11-27

### Added
- Improved keyboard delete behavior and auto-navigate to new flows (#62)

### Fixed
- Proper multi-level ghostpad handling in WHEP input (#64)
- GStreamer 1.26.2 compatibility: Add libnice and update gst-plugins-rs (#63)
- Build only AMD64 Docker images to reduce publish time (#61)

---

## [0.2.3] - 2025-11-26

### Fixed
- Extend Docker publish timeout to 2 hours (#59)

---

## [0.2.2] - 2025-11-26

### Fixed
- Use correct trunk architecture for ARM64 Docker builds (#57)

---

## [0.2.1] - 2025-11-26

### Added
- ARM64 Docker support and architecture labels (#55)
- Trigger Docker publish on tag creation (#53)

---

## [0.2.0] - 2025-11-26

### Added
- PostgreSQL storage support (#47)
- Frontend GUI improvements: UX, theming, and keyboard shortcuts (#50)

### Changed
- **Breaking:** Rename backend crate and binary from `strom-backend` to `strom` (#49)
- **Breaking:** Update default ports (backend 3000->8080, trunk 8080->8095) (#48)

### Fixed
- Clear error message for port binding failures (#51)

---

## [0.1.8] - 2025-11-25

### Fixed
- Hardcode Docker image name to eyevinntechnology/strom (#45)

---

## [0.1.7] - 2025-11-25

### Fixed
- Remove invalid sha tag from Docker publish workflow (#43)

---

## [0.1.6] - 2025-11-25

### Changed
- Split Dockerfile into separate frontend and backend builders for optimization
- Update trunk to v0.21.14 in Docker

### Fixed
- Docker frontend URL detection and build optimizations (#41)

---

## [0.1.5] - 2025-11-24

### Added
- WHIP/WHEP WebRTC blocks with statistics visualization (#30)
- Thread priority configuration for GStreamer streaming threads (#31)
- RFC 7273 clock signaling for AES67 SDP generation (#29)
- RTP jitterbuffer statistics display for AES67
- Human-readable labels for block properties (#28)
- 6 GUI improvements for flow management and monitoring (#28)

### Fixed
- AES67 Input: Disable RTCP, handle SSRC changes (#32)
- Windows thread priority conversion (#35)
- Use `mediaclk:sender` for local clocks per RFC 7273 (#34)
- PTP/NTP clock sync status detection (#33)
- Reduce log verbosity for element state changes (#38)
- WHIP output error handling with multiple bus handlers (#37)
- Various improvements to WHEP input and AES67 output (#36)

---

## [0.1.4] - 2025-11-21

### Added
- Session-based login with HTML form and password manager support (#18)
- Dual authentication support (session login + API keys)
- Native GUI auto-authentication

### Fixed
- CORS configuration for credentials support
- Switch Docker cache from registry to GitHub Actions (#23)
- Build Docker image in headless mode to fix CI hang (#25)
- Pass backend port to native GUI frontend (#22)
- Auto-detect WSL and default to X11 for clipboard compatibility (#20)

---

## [0.1.3] - 2025-11-21

### Fixed
- Add verbose output for Docker build debugging (#19)

---

## [0.1.2] - 2025-11-20

### Fixed
- Switch to Docker registry cache for better build performance (#16)
- Reduce resource usage in Docker builds to prevent compilation hangs
- Disable Docker build attestations to prevent hangs (#15)

---

## [0.1.1] - 2025-11-20

### Added
- Manual dispatch to Docker publish workflow (#11)
- README enhancements: CI/CD info, getting started guide, screenshot (#12)

### Changed
- Disable ARM64 Docker builds temporarily to improve publish time (#14)

### Fixed
- Update Docker Hub organization to eyevinntechnology (#13)

---

## [0.1.0] - 2025-11-14

### Added - Backend
- Complete Cargo workspace structure (types, backend, frontend)
- Axum web server with CORS and static file serving
- Full REST API for flow management (CRUD operations)
- GStreamer pipeline integration:
  - Pipeline creation from flow definitions
  - Element instantiation and property configuration
  - Pad linking with validation
  - Start/stop/pause pipeline control
  - State management and tracking
- Element discovery and introspection API
- JSON file storage backend with async I/O
- OpenAPI documentation with Swagger UI at `/swagger-ui`
- Structured logging with tracing
- Configuration system (environment variables + config file)
- Auto-start flows on server boot
- Health check endpoint

### Added - Frontend
- egui-based WebAssembly UI
- Custom node-based graph editor:
  - Drag nodes to reposition
  - Click-and-drag to create links between pads
  - Pan canvas (drag on background)
  - Zoom canvas (mouse wheel)
  - Grid background for alignment
  - Visual feedback for selected nodes
- Element palette panel:
  - Search functionality
  - Category filtering
  - Pre-loaded with 17 common GStreamer elements
  - Element descriptions and tooltips
- Property inspector:
  - Type-appropriate input widgets (text, number, slider, checkbox)
  - Common properties for well-known elements
  - Custom property support
- Flow management:
  - Create new flow dialog
  - Flow list sidebar
  - Delete flow functionality
- Pipeline controls:
  - Start/Stop buttons
  - State visualization with color-coding
  - Auto-start toggle
- API client with full CRUD support
- LocalStorage integration for async state handling
- Trunk build configuration
- Dark theme UI

### Added - Shared Types
- Domain models: Flow, Element, Link, PipelineState
- API request/response types
- OpenAPI schema support with utoipa
- Serde serialization
- UUID support with WASM compatibility (js feature)

### Technical
- Full Rust implementation (backend + frontend)
- WebAssembly compilation for frontend
- Comprehensive error handling
- Unit and integration tests
- Development and production build configurations

---

## [0.0.1] - Initial Architecture

### Added
- Project architecture design
- Technology stack selection
- Development roadmap
- README with project overview

---

## Version Numbering

This project follows [Semantic Versioning](https://semver.org/):
- MAJOR version for incompatible API changes
- MINOR version for new functionality in a backwards compatible manner
- PATCH version for backwards compatible bug fixes

## Categories

- **Added**: New features
- **Changed**: Changes to existing functionality
- **Deprecated**: Soon-to-be removed features
- **Removed**: Removed features
- **Fixed**: Bug fixes
- **Security**: Security-related changes
