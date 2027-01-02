# Replay Control API

> Code is the source of truth — this may have drifted; read the code for the current implementation.

Media players in timeline mode (`mode = timeline`) that share a `group` form a **replay group**: one cursor and one speed for all angles. The group shares time, not frame numbers. The cursor is an instant on the group's time axis, and each angle shows its latest frame that starts at or before it. This page describes how to drive a group from outside: discovery, the commands, what they return, the events, and the state. This is **API version 2**.

The built-in operator page `/player/replay/{flow_id}/{group}` drives the group with this API only. Around it, the page also:

- reads the flow (`GET /api/flows/{flow_id}`) to find the group's players and the vision mixer they feed;
- picks angles through the vision mixer API (`PUT .../blocks/{mixer}/preview`, `POST .../transition`, `GET .../state`);
- finds its monitors with `GET .../blocks/{mixer}/pgm-endpoint` and `multiview-endpoint`, and plays them with the shared WHEP client (`/static/whep.js`). Without a vision mixer it asks `GET .../blocks/{player}/whep-endpoint?pad=video_out` for each player's own WHEP output and shows one player at a time (keys 1–9 or the player buttons choose which);
- keeps marks and clips in the browser's `localStorage`, so they belong to that browser.

The diagnostics page `/player/replay-diagnostics/{flow_id}/{group}` shows the state and the engine diagnostics, and measures the time from a command to the picture on screen.

## Endpoints

| Method | Path | Body | Returns |
|---|---|---|---|
| `GET` | `/api/replay` | | every replay group of the server, with `api_version` and `features` |
| `GET` | `/api/replay/{flow_id}` | | the flow's groups, same shape |
| `GET` | `/api/replay/{flow_id}/{group}` | | one group |
| `POST` | `/api/replay/{flow_id}/{group}/command` | a command | the command result |
| `GET` | `/api/replay/{flow_id}/{group}/state` | | the group state |
| `GET` | `/api/replay/{flow_id}/{group}/diagnostics` | | engine diagnostics |
| `GET` (WebSocket) | `/api/replay/{flow_id}/{group}/ws` | commands | state, events, acks, errors |
| `GET` | `/api/flows/{flow_id}/source-offsets` | | the flow's offset per source (see [Source offsets](#source-offsets)) |
| `PATCH` | `/api/flows/{flow_id}/source-offsets` | offsets to set or remove | the flow's offsets after the change |
| `GET` | `/api/flows/{flow_id}/replay-still/{source_id}?t=` or `?utc=` | | one JPEG frame of a TAMS source (see [Stills](#stills)); feature `still` |

The schema is in the OpenAPI spec under the `replay` tag. Every WebSocket message is one `ReplayWsMessage`, tagged by `type`.

### Discovery

```json
{
  "api_version": 2,
  "features": ["follow_live", "client_ref", "mark_at", "offset_ms", "jog_grid", "start_mode", "diagnostics", "source_switch", "cue_next", "source_offsets", "follow", "audio", "audio_levels", "audio_tracks", "audio_out_tracks", "still", "clip_source", "clip_audio_tracks", "audio_transitions", "video_transitions"],
  "groups": [
    {
      "flow_id": "...", "group": "r1", "time_domain": "tai", "ready": "ready",
      "grid": {"output": {"fps": "50/1", "frame_ns": 20000000.0}, "source": {"fps": "50/1", "frame_ns": 20000000.0}},
      "angles": [{"block": "cam1", "name": "Camera 1", "source_id": "<TAMS flow id>", "source": "tams+https://gateway.example.com/flows/<id>"}],
      "source": "tams+https://gateway.example.com"
    }
  ]
}
```

- A group exists only while its flow runs. A group that does not run is 404, or missing from the lists.
- `source` is a URI without credentials. The group's `source` is the store the angles share, if they share one.
- A player without a `group` has a group of its own, `@<block id>`.
- `GET /api/version` has `process_started_at`. A client that sees a new value knows the server restarted.

### The WebSocket

- The socket sends the state every 50 ms. `?state_ms=200` sets another rate (50 to 1000).
- `?diagnostics=1` adds a `{"type": "diagnostics", ...}` after each state.
- A command may carry a `seq`. It is echoed in the reply: `{"type": "ack", "seq": 7, ...result}` or `{"type": "error", "seq": 7, "code": "...", "error": "...", "client_ref": "..."}`.
- When the socket falls behind and drops events, it sends `{"type": "lagged", "missed": 3}`. Read the state then. The `event_seq` of the events also shows the jump.
- A WebSocket ends with its group: it closes (code 1001) once the group's players are gone, when the flow stops or is deleted, or when a new run of the flow makes a new group. Reconnect to follow the next run. An open socket does not keep the group alive.

### Errors

| HTTP | Code | When |
|---|---|---|
| 400 | `invalid` | Malformed command, unknown `cmd` or field, a value out of range (speed outside ±8, bad `t` or UTC text, not exactly one field in a target, `out` before `in`, a `client_ref` over 64 characters, a `margin_ms` over 60000, a mark `label` over 256 characters). |
| 404 | | No replay group with that name in that flow (the flow is not running). |
| 409 | `conflict` | The command is valid but does not apply now: no media yet, a jog before the frame rate is known, a `utc` target when the time domain is not `tai`, `until` behind the cursor, a mark before any picture has gone out. |
| 409 | `out_of_range` | A cue or `mark {at}` wholly outside the media. |

On REST the code is the error body's `error` field, the reason its `details`. On the WebSocket it is `code`. A refused command changes nothing.

## Time

- **`t`** is the group's time: integer nanoseconds, always as a decimal string (it does not fit in a JavaScript number; read it with `BigInt`). It is exact and stable over restarts and retention. It is what a client stores.
- **`time_domain`** says once per group what `t` is:

| `time_domain` | `t` | `utc` |
|---|---|---|
| `tai` | TAI ns since 1970-01-01 TAI: the same number as a TAMS timestamp `"<s>:<ns>"` | given (RFC 3339, ms) |
| `unanchored` | ns synced between the angles, but no real time (test material) | `null` |
| `unknown` | an angle has not read its index yet | `null` |

- An **instant** is `{"t": "...", "utc": "..."|null}`: the cursor, marks, the cue's `in` and `out`, the media's edges, extents and gaps.
- A **frame** is `{"t": "...", "utc": ..., "frame_in_second": 24}`: the frame of the **output** grid (the output's frame rate) that holds an instant. `t` is the frame's start, `frame_in_second` is the `FF` of a timecode `HH:MM:SS:FF`. A frame is `null` until the grid is known. Where both are given they stand side by side, `{"at": instant, "frame": frame}`; the exact `t` is never replaced by the frame's start.
- The group has two grids: `output` (timecodes) and `source` (the finest source rate). `jog` steps on the group's `jog_grid`, `source` by default, so slow motion from a high-frame-rate source shows every source frame.
- There are no absolute frame numbers. Positions are `t`, lengths milliseconds, and frames only relative steps (`jog`). A position in ms is `(t − range.start.t) / 1e6`, computed with `BigInt`.

### Targets

A command names a point with an object of **exactly one** field:

| Field | Meaning | Example |
|---|---|---|
| `t` | Group time, exact. | `{"t": "1795526557010000000"}` |
| `utc` | RFC 3339. Lands on the start of the **output** frame (the grid of `frame` and timecodes) nearest it, within half an output frame. So a frame's UTC from the API, or a timecode typed in, seeks back to that frame whatever the sources' rates; each angle then shows its source frame that holds that point. 409 unless the domain is `tai`. | `{"utc": "2026-11-24T13:21:56.080Z"}` |
| `from_live_ms` | Milliseconds before the live edge. `0` is the last frame every angle has (`range.live_edge − 1`). | `{"from_live_ms": 8000}` |
| `rel_ms` | Milliseconds from the cursor when the command arrives, negative is back. In `cue` and `play {until}` every field counts from the same cursor. | `{"rel_ms": -2000}` |

Targets outside the media:

- `seek` and `jog` clamp to what is there (`range.start` to `range.end − 1`).
- `cue` gives 409 `out_of_range` when the range is wholly outside. A range partly outside is clamped. `play {until}` is never wholly outside: `until` must be ahead of the cursor (behind it in reverse), else 409 `conflict`.
- `mark {at}` outside the media gives 409 `out_of_range`.

## Commands

Every command may carry `client_ref` (a string of at most 64 characters). It is echoed in the response and in the events the command causes, also later ones such as `ended` when a clip ends:

- The end of a cue (`ended`, or `live` with `end_action: live`; cause `cue_end` or `media_end`) carries the **cue's** ref: the one of the `cue` or `play {until}` that set it, or of a later `play` with a ref that plays it. Other commands while the cue is held (`speed`, `ramp`, `follow_live`, `play` without a ref) do not change it; a new cue replaces it, and it goes when the cue does.
- `caught_up` and `edge_moved` carry the ref of the last command that changed the motion (not `follow_live` or `mark`).
- `live` with cause `live` carries the `live` command's ref.

| `cmd` | Fields | What it does |
|---|---|---|
| `seek` | `to`, `speed?` | Go to the point. Keeps the speed (during a ramp, the ramp's speed now), or sets `speed` in the same step. |
| `jog` | `frames` | Pause and move a number of frames on `jog_grid`. The cursor rests in the middle of the frame. |
| `speed` | `speed` (−8..8) | Set the speed where the cursor is. `0` pauses. |
| `play` | `speed?` (default 1), `until?`, `end_action?` | Play. With a cue: within half a frame of the end play runs to, play starts again from the other end. `until` sets a new cue `[min(cue.in, cursor), until)`. `end_action` without `until` and without a cue is 400. |
| `pause` | | Speed 0 where the cursor is. |
| `ramp` | `to`, `duration_ms` (0–60000) | Change the speed linearly from the speed now to `to`; the server runs the ramp. |
| `cue` | `in`, `out`, `end_action?`, `source?`, `block?`, `audio_tracks?`, `fade_in_ms?`, `fade_out_ms?` | Hold `[in, out)` and park, paused, on `in`. With `source`, angle `block` also switches to that source (see below). `audio_tracks` is the clip's own choice of audio tracks (see "The clip queue" below). |
| `uncue` | | Drop the cue and empty the queue. The cursor, the speed and a running ramp stay. |
| `live` | `margin_ms?` (0–60000) | Play at 1x from the live edge minus the margin. `margin_ms` sets the margin for the whole group for the rest of the run; leave it out to keep the group's margin. |
| `end` | | Go to the last frame every angle has, pause, drop the cue. |
| `mark` | `label?` (≤ 256 characters), `at?` | Stamp the picture going out now, or the point `at`. Changes nothing. |
| `follow_live` | `on` | Whether the group goes live by itself (`false`: review mode). |
| `audio` | `on`, `audio_tracks?` | The audio switch, default `true` (state field `audio`). Audio is heard only when it is on and the group plays forward at exactly 1x; at any other speed, in reverse or paused the audio outputs are silent. The motion does not change. `audio_tracks` chooses which audio tracks are heard, a list of 0-based indices (the k-th audio track of the source's segments), for every player of the group (state field `audio_tracks`). Absent means all tracks, so a command without it also undoes an earlier choice; `[]` is silence. The chosen tracks are summed. A player that lacks an index plays nothing for it, which is not an error (the angles of a group may have different track counts; see `audio_track_info`). An index of 8 or more, the most tracks a source keeps, is refused with 409 `out_of_range` and changes nothing. A track that joins or leaves the choice gets a short crossfade (about 5 ms), as any other edge. Additive: older clients do not send it, and the field is the only change to the command. |
| `source` | `source`, `block?` | Switch angle `block` to another source. The motion does not change. |
| `decoded_budget` | `block?`, `mb?` (0–65536) | How much decoded video the player of angle `block` keeps, in MiB, while the flow runs (see [Decoded budget](#decoded-budget)). The motion does not change. Feature `decoded_budget`. |
| `cue_next` | `in`, `out`, `speed?` (0–8, not 0; default 1), `end_action?`, `source?`, `block?`, `replace?`, `audio_tracks?`, `transition?`, `fade_out_ms?` | Queue a clip to play when the clip playing reaches its out point (see below). The motion does not change. |
| `clear_queue` | | Empty the queue. The clip playing goes on to its out point and its end action. |
| `follow` | `group`, `offset_ms?` | Take this group's cursor and speed from another group of the same flow, `offset_ms` later (default 0). The group's own motion and queue are replaced. Every other command is refused (409) until `unfollow`, except `audio` and `decoded_budget` (not motion: the group takes them and answers with the leader's cursor). |
| `unfollow` | | Stop following. The cursor and speed go on from where the group is, with no cue, not live. |

`end_action` is `freeze` (default), `loop` or `live`.

### Decoded budget

Each player keeps decoded pictures around the cursor within a budget: `STROM_REPLAY_DECODED_MB` (MiB), else 768. `{"cmd": "decoded_budget", "block": "<angle>", "mb": n}` sets it for one player of a running group, for example a small one for a camera that is not on air. `block` may be left out when the group has one angle. Without `mb` the player goes back to its default. The setting is not stored: it lasts until the flow stops. A group with no media yet answers 409, an unknown `block` or an `mb` over 65536 is 400, and an export (`pacing offline`) answers 409.

- The segment under the cursor and the next stay decoded whatever `mb` says, so `mb: 0` means those two. With 500 ms segments at 100 fps that is 100 pictures, about 330 MB at 1080p NV12; 2 s segments give four times as many.
- With a small value, jogging backwards or seeking far forward waits for a decode.
- A transition that does not fit is shortened or cut, with the warning that names the clip. A transition already read plays as planned.
- Lowering it does not promise that GPU memory is returned at once: a decoder keeps its picture buffers until it is closed.

### What each command does to the motion

`=` is unchanged. **Live\*** means: off, but with `follow_live` on the group goes live by itself (cause `caught_up`) when it plays forward without a cue and reaches the live point; the speed becomes 1x and a ramp ends. Play that starts at or ahead of the live point (`end` then `play`, a seek near the edge, `play {speed: 2}` while live) has reached it once it runs at 1x or faster (with a ramp: and ramps to 1x or faster): it goes live at once. If it is then more than 250 ms ahead of the live point on the smooth edge estimate, it goes back to that point, since 1x from closer to the edge would hold at the edge on every step. Slower play from there stays slow motion: the edge runs away from it. Forward play that has not gone live stops on the last frame every angle has, at its speed, until media grows. With `follow_live` off it never goes live.

| `cmd` | cursor | speed | cue | live | ramp |
|---|---|---|---|---|---|
| `seek` | → `to` (clamped) | `=` (the ramp's now), or `speed` | kept if it holds `to`; else dropped (the queue is emptied) | Live\* | ends |
| `jog` | ± frames on `jog_grid` | 0 | kept if it holds the target; else dropped (the queue is emptied) | off | ends |
| `speed` | `=` | `speed` | kept | Live\* | ends |
| `play` | `=`, at the cue's end → the other end | `speed` (1) | kept; `until` sets a new one | Live\* | ends |
| `pause` | `=` | 0 | kept | off | ends |
| `ramp` | `=` | → `to` over the time | kept | Live\* (the ramp is cut at live) | starts |
| `cue` | → `in` | 0 | set | off | ends |
| `uncue` | `=` | `=` | dropped (the queue is emptied) | as before (a group with a cue is not live); Live\* when playing forward | goes on |
| `live` | → edge − margin | 1 | dropped | **on** | ends |
| `end` | → last common frame | 0 | dropped | off | ends |
| `mark` | `=` | `=` | `=` | `=` | `=` |
| `follow_live` | `=` | `=` | `=` | `=` (off if `on: false` and live) | `=` |
| `source` | `=` | `=` | `=` | `=` | `=` |
| `cue_next`, `clear_queue` | `=` | `=` | `=` | `=` | `=` |

**Note:** with `follow_live` on, `play {speed: 2}` or a ramp towards 2x while the group is live reaches the live point almost at once and is 1x live again. A cue or `follow_live: false` stops that.

### Cue and bounded play

- `out` is exclusive. `freeze` holds the last frame that starts before `out` (or `in` when playing in reverse) and sends an `ended` event. When a clip has stopped at its `out` with nothing queued, each player frees its decoded pictures except the one shown and closes its decoders after about a second; the next command (other than `decoded_budget`, which leaves them freed) decodes again, so the first new picture after it takes longer.
- `loop` wraps to the other end. `live` goes live at the margin, drops the cue, and sends a `live` event.
- On media that no longer grows, an `out` past the media ends play where the media does (cause `media_end`). While the media grows, play holds at the edge until the media reaches `out`.

### Switching source

`source` and `cue {source}` point one angle (a player) at another source while the flow runs, without a rebuild. A clip group can then be a small pool of players that are pointed at the camera each clip needs.

- `source` is a URI as the player's `source` property takes it: `tams+https://<gateway>/flows/<flow_id>` or a directory under the media path. It must be in the player's store: the same TAMS gateway (the block's credentials are only sent there), or another local directory.
- `block` names the angle. It may be left out when the group has one angle.
- The group must be on real TAI (`time_domain: tai`). In an `unanchored` group each angle has a time base of its own, and a new source would move the group's axis: 409 `conflict`. Also 409 while the domain is `unknown`, and for an export. An unknown `block`, a missing `block` in a group of several angles, or a source that does not parse or open is 400 `invalid`. A refused `cue {source}` changes nothing, the cue included.
- The range of a `cue {source}` is checked against the media of the source it names, not of the source the angle shows: the two need not overlap in time. A range wholly outside that source's media (or a source with none) is 409 `out_of_range`, also when another angle has media there. The answer waits for one read of the store (the source's first and last segment, at most 10 s); a store that cannot be read is 400 `invalid`. `from_live_ms` and `rel_ms` still count from the group's live edge and cursor at the time of the command.
- While the switch is pending the group's range covers both the source shown and the new one.
- A queued clip whose source the angle never comes to show (it failed, or the clip started before it was prepared) still plays its time, with the picture held. Its media is in the group's range only while the clip plays. `cue`, `cue_next` without a source, `live`, `end`, `uncue` and `play` with `until` do not count it. When the clip reaches its `out` with nothing queued, its cue is dropped and the cursor holds inside the media shown.
- The player keeps its decoders and output. It fetches and decodes the new source at the cursor, holds its last picture until the new source has the frame for the cursor, then shows it and sends `source_changed`. A cue parks on `in`, so `cue {source}` followed by `play` starts from a decoded frame. For a switch without a visible hold, cue the clip in a group that is not on air (A/B groups through the mixer).
- While it switches, the angle state has `pending_source`, and the player holds two sources' frames, each within half the decoded budget.
- The switch gives up, and the old source stays, when the new source is not on real TAI, cannot be decoded, decodes into another layout (size, format) than the output, or gives no picture within 10 s. It sends `source_failed` with the reason. A later switch replaces one still pending (`source_failed`, "replaced"). When a switch is given up the group's range is the shown media again: a cue that lay only in the new source's media is dropped, the clip queue with it, and the cursor holds, paused, inside the range.
- Both events carry the `client_ref` of the command that asked for the switch. After the switch the group's range follows the new source (`range_changed`), and discovery shows the new `source`.
- The angle takes the new source's offset (see [Source offsets](#source-offsets)), else its own `offset_ms`.

### Follow

A group that follows has the leader's cursor and speed at the same running time, plus `offset_ms`: the group's players show that instant. The state has `following: {group, offset_ms}` (null otherwise), and its motion is the leader's with `live` false and no cue. `follow` is refused (409) for a group the flow does not have, for the group itself and for a cycle. If the leader goes away the group stops following and holds where it was. The leader does not know it is followed. A use: a wall of angles that follows the player that plays a clip. `live_while_held: true` shows the live picture while the leader is only cued, held on the first frame of its cue; from the moment it plays or is moved (held mid-clip too) the group is at its moment.

### The clip queue

`cue_next` queues clips that play one after the other without a gap, each from its `in` at its own `speed`. The queue only runs clips: the playlist (order, editing, several operators) is the client's, which fills the queue one clip ahead or more.

- The clip playing is the group's cue. When forward play reaches its `out` and a clip is queued, the group plays that clip from the running time the out point was reached: the tick before shows the last frame before `out`, the next tick the new clip's `in` (moved on by the time since the out was reached, at the clip's speed). The clip becomes the cue, with its `end_action`, and its `client_ref` is the cue's.
- With a clip queued the clip playing ends at its `out` even with `end_action: loop`. With nothing queued its own `end_action` applies (`freeze`, `loop`, `live`). A clip queued after the clip playing has ended (frozen at its `out`) waits: `play` starts it, from its `in` at its `speed` (or the `speed` the `play` gives), with `item_started` (cause `play`). Without a clip queued, `play` on a frozen clip plays it again from its `in`. A `cue` drops the clip playing, not the queue: the queue starts its next clip at the new cue's `out`.
- Each player prepares the next clip while the current one plays: a second lane, fetched and decoded at the clip's `in` with the clip's `source` for angle `block`, else with the source the angle shows. It is shown from the tick the clip starts on, with what is decoded by then (the last picture holds until the rest is). One clip ahead is prepared at a time; while it is, each lane gets half the decoded budget.
- `audio_tracks` on `cue` or `cue_next` (feature `clip_audio_tracks`) is the clip's own choice of audio tracks, with the values of the `audio` command's: 0-based indices, `[]` for silence, an index of 8 or more refused with 409 `out_of_range`, changing nothing. It is used instead of the group's choice from the first sample of the clip, in `audio_out` and on every `audio_out_<k>`; a queued clip before it keeps its own up to the switch. Left out, the clip has the group's choice. It lasts as long as the clip's cue: an `audio` command meanwhile changes the group's choice (and the on/off switch at once), not the clip's; `seek`, `jog` and `play` inside the cue and `play` with `until` keep it; a new cue, or leaving the cue, drops it. The state field `audio_tracks` stays the group's choice. A group that follows another uses its own `audio` choice.
- `source` and `block` are checked as for `source` (409 without a common time, 400 for an unknown angle or a source that does not open). The range of a `cue_next` with a `source` is checked against that source's media, as for `cue {source}`. `source_changed` (or `source_failed`) comes with the clip's `client_ref` when the angle shows it. A clip on the source the angle shows sends no source event.
- `rel_ms` targets count from the cursor when `cue_next` arrives. `out` not after `in`, or a speed that is not forward, is 400; a range outside the media is 409 `out_of_range`; a full queue (64 clips) is 409 `conflict`.
- `replace: true` empties the queue before the clip is added. `clear_queue` empties it. `live` and `end` leave clip play and empty it too, and so does any command that drops the cue: `uncue`, or a `seek` or `jog` out of the cue (a queue without a clip to follow means nothing); other commands keep it (pause a clip, play on, and the queue goes on at its out).
- Events: `ended` with the ref of the clip that ended, then `item_started` with the ref of the clip that started, both with cause `cue_end`. The state's `queue` has the clip's ref (`clip_ref`) and how many clips wait (`waiting`).
- `play {speed}` changes the clip playing only; the next clip plays at its own `speed`. Video transitions are made by the replay player, see [Video transitions](#video-transitions).

### Video transitions

With the feature `video_transitions`, `cue_next` takes a `video_transition` (the picture into that clip from the one before it), `cue` a `video_fade_in`, and both a `video_fade_out`. The fields, values and limits are those of the offline `clips` items (see [Offline export: video transitions](#offline-export-video-transitions)); a value outside them is 400 and changes nothing. Left out, the pictures are as without this feature. The clips' times, audio and events never change. Code is the source of truth: this may have drifted.

- A cued clip that waits shows its first picture; its `video_fade_in` starts on `play`.
- `video_fade_out` is used when nothing is queued behind the clip, and not with `end_action: loop`. The colour is held while the clip is held at its `out`; `end_action: live` cuts to live.
- A pause holds the picture and `play` goes on with the transition.
- A `seek`, a new `cue`, another speed, a source switch or removing the queued clip ends a transition with a cut. Queuing the same clip and transition in its place (`replace: true`) does not interrupt it. None starts while a `ramp` is changing the speed.
- The pictures a transition needs are read ahead of the boundary. The transition is shortened when the recording has too little media beyond the clip's points or the read is late, and is a cut with none, or when the incoming clip has no picture in time.
- A transition's pictures must fit in the player's decoded budget, `STROM_REPLAY_DECODED_MB` (MiB, default 768, per player; GPU memory when frames are decoded there), or what the [`decoded_budget`](#decoded-budget) command set. The read waits for room, and a transition that does not get it in time is shortened or becomes a cut, with a warning that names the clip. Estimates from the picture size, not measured: a 1000 ms mix at an output of 50 fps keeps about 51 pictures a side, about 160 MB at 1080p50 (320 MB for both sides) and 630 MB at 2160p50 (1.3 GB for both). Both sides must fit together, beside an old clip's pictures not yet freed, so 2160p needs a higher value than the default.
- Between clips of different picture sizes (`layout_changes` on) the output keeps the outgoing clip's size for the whole transition, with the incoming picture scaled into it, proportions kept and black borders. It changes to the incoming clip's size on the first frame after the transition. Interlaced pictures of different sizes cut, as do pictures in different memory or formats.
- A group that follows another cuts.

### Audio transitions

With the feature `audio_transitions`, `cue_next` takes a `transition` (the audio into that clip from the one before it), `cue` a `fade_in_ms`, and both a `fade_out_ms`. The offline `clips` items take the same and give the same levels. Left out, the audio is as without this feature. The picture, the clips' times and the events never change.

| `transition` field | Values | Default |
|---|---|---|
| `type` | `cut`, `mix` (crossfade), `fade_in`, `fade_out`, `v_fade` | required |
| `duration_ms` | 0–2000, playback time | 0, which is a cut |
| `alignment` | `centred`, `start`, `end`: where it sits at the boundary, the moment the picture changes | `centred` |
| `offset_ms` | −2000–2000: earlier (negative) or later, also for a cut | 0 |
| `curve` | `equal_power`, `linear`; only for `mix` | `equal_power` |

- `fade_in_ms` and `fade_out_ms` are 0–2000. A value outside a limit is 400 `invalid`.
- The fade-in starts at the clip's `in`. The fade-out ends at its `out` and is used only when nothing is queued behind the clip; a looping clip has none.
- A clip heard only in part (media missing after the outgoing `out` or before the incoming `in`) gets a shortened transition, as does one queued after its transition should have started. A transition does not start before the one before it has ended.
- In real time the audio around a boundary is read ahead of it. If by the boundary the recording has not reached the outgoing clip's `out`, or has too little after the incoming `in`, the change is a cut.
- A clip that does not play at 1x is silent: the other one fades to or from silence.
- A pause, a seek, a new cue, a speed change, removing the queued clip, or an `audio` command that changes what is heard (the switch, or the tracks of a clip without its own `audio_tracks`) ends a transition with a 5 ms fade. Replacing the queued clip with the same clip and transition does not.
- `audio_out` and every `audio_out_<k>` get the same transition, and stay within full scale while mixing.
- A group that follows another has no transitions.

### Source offsets

A time offset belongs to the source (the camera), not to the player that shows it. A flow has one offset per source, the flow property `source_offsets_ms`: every player that shows the source uses it, in every group of the flow, after a `source` switch and for a queued clip on that source. A player's own `offset_ms` applies only to a source the flow does not list (and is how flows from before this worked).

- The key is the source as the angle shows it: its `source` (the URI without credentials, e.g. `tams+https://<gateway>/flows/<flow_id>`) or its `source_id` (the TAMS flow id, or the directory name). The URI wins when both are listed.
- The value is ms, within ±86400000 (a day), positive later on the group's axis, as `offset_ms`.
- `PATCH /api/flows/{flow_id}/source-offsets` with `{"offsets_ms": {"<source>": 2500, "<other>": null}}` sets the named sources and removes those given `null`; the others stay. An empty source or a value out of range refuses the whole change (400 `invalid`). The flow is saved, and a running flow's players move at once (the state's `offset_ms` per angle shows the offset in use). `GET` returns `{"offsets_ms": {...}}`.
- Saving the whole flow (`PUT /api/flows/{flow_id}`) with offsets in its body sets them too; there, an entry out of range is left out with a warning. A body without any keeps the stored ones, and `PATCH /api/flows/{flow_id}/properties` always keeps them: a client that does not know them cannot move the players back. Remove them through `source-offsets`.

### Stills

`GET /api/flows/{flow_id}/replay-still/{source_id}?t=<ns>` (or `?utc=<RFC 3339>`) returns one JPEG, `image/jpeg`, about 320 px wide (the height follows the picture), of a camera at a time in TAMS. A client asks for it by the feature `still` in `features`. It is for a thumbnail of a clip's In point.

- `{flow_id}` is a running flow with a replay player (Media Player, mode `timeline`) on a TAMS source. The store, its credentials and the source's time offset come from the flow; the route takes no credentials of its own. With a flow that does not run, 409 `not_running`; with none on a TAMS source, 409 `no_tams_source`; with an unknown flow, 404.
- `{source_id}` is the TAMS flow id (a UUID) of the camera. The flow does not have to list it: any source in the store of the flow's player works, and the player's own `offset_ms` applies when it is the source that player shows. An id the store does not know is 404 `unknown_source`.
- The time is on the group's axis, as in a command: `t` is integer nanoseconds as a decimal string, `utc` is RFC 3339 and needs media on real TAI. Give exactly one (400 `invalid` otherwise). The source's offset (the flow's `source_offsets_ms`, see [Source offsets](#source-offsets)) is taken off, and the frame is the one a player shows at that time: the latest source frame at or before it. A few frames off is accepted.
- Strom lists the one segment that covers the time, downloads it, decodes it on the CPU in a temporary pipeline that is not a flow (it has no id, is not saved and is not in the flow list) and encodes the JPEG. It stores nothing. Segments of H.264 in MPEG-TS or MP4 only (422 `unsupported` otherwise); a segment that does not decode is 422 `decode_failed`.
- No segment at the time is 404 `gap` (a hole in the media) or 404 `out_of_range` (before the first or after the last segment); a segment the store lists but no longer has is 404 `gone`; a store that cannot be read is 502 `store_error`.
- One still is made at a time on the server, whatever the flow. Another request that arrives meanwhile is refused at once with 429 `busy`; ask again shortly. The refusal keeps the CPU and memory use bounded and needs no queue; a client that wants many stills sends them one after the other.

### Going live by itself

A group that follows live keeps to the margin. If the live point moves ahead of the cursor by more than one step of the edge (plus 250 ms), the group jumps forward to it and sends a `live` event with cause `edge_moved`. This happens when `live` came while an angle's index still lagged, for example right after a start.

## Command result

The result is the group's motion after the command, the command's `client_ref`, and the mark for `mark`:

```json
{
  "cursor": {"at": {"t": "1795526557010000000", "utc": "2026-11-24T13:21:20.010Z"},
             "frame": {"t": "1795526556980000000", "utc": "2026-11-24T13:21:19.980Z", "frame_in_second": 24}},
  "speed": 0.5,
  "live": false,
  "cue": {"in": {...}, "out": {...}, "end_action": "freeze"},
  "ramp": null,
  "client_ref": "clip-17",
  "mark": {"label": "goal", "at": {...}, "frame": {...}, "angles": [{"block": "cam1", "shown": {...}}]}
}
```

- `mark.at` without `at` in the command is the group time of the last tick the players pushed. A cue from `{"t": mark.at.t}` shows the same pictures.
- `mark.angles[].shown` is each angle's source frame, on the angle's own grid: the one it pushed, or with `at` the one that holds that point.

## Events (WebSocket)

```json
{"type": "event", "event_seq": 41, "event": "ended", "cause": "cue_end", "client_ref": "clip-17", "at": {...}}
{"type": "event", "event_seq": 42, "event": "live", "cause": "caught_up", "at": {...}}
{"type": "event", "event_seq": 43, "event": "range_changed", "cause": "retention", "range": {...}}
{"type": "event", "event_seq": 44, "event": "ready", "cause": "media", "ready": "ready"}
```

| `event` | Fields | When |
|---|---|---|
| `ended` | `at` | Bounded play reached its end with `freeze`. |
| `live` | `at` | The group went live (by `live`, an end action, catching up, the edge moving, or `start_mode: live`). |
| `range_changed` | `range` | The start or end of the media changed other than by the edge growing: retention removed the start, an angle came, went or was replaced by another (also by a source switch), a hole filled, the end or the live edge went back. The edge growing is in the state. |
| `ready` | `ready` | The group's readiness changed. |
| `source_changed` | `block`, `source` | Angle `block` shows its new source (cause `source`). |
| `source_failed` | `block`, `source`, `error` | Angle `block` gave up a switch and stays on its old source (cause `source`). |
| `item_started` | `at`, `waiting` | The queue started its next clip at `at` (its `in`); `client_ref` is the clip's, `waiting` the clips still queued (cause `cue_end`). |

- `event_seq` goes up by one per event of the group. A jump means a missed event.
- `cause` is the command that caused the event (`seek`, `play`, `live`, ...), or what happened by itself: `cue_end`, `media_end`, `caught_up`, `edge_moved`, `retention`, `media` (the media changed otherwise, or readiness changed), `start_mode`.
- `client_ref` is there when a command with a `client_ref` caused the event.

## State

`GET .../state` and the WebSocket's `{"type": "state"}` carry the same `ReplayState`. Unknown values are `null`, never `0`.

| Field | Meaning |
|---|---|
| `time_domain` | `tai`, `unanchored` or `unknown`. |
| `ready` | `indexing` (an index is not read), `warming` (read, but frames are not decoded in time yet), `ready`. The group is ready when every angle is; an angle is ready for the run once ten ticks in a row found their frame. |
| `grid` | `output` and `source`, each `{fps, frame_ns}` or `null`. |
| `jog_grid`, `follow_live` | As the properties and commands set them. |
| `audio_tracks` | The tracks the `audio` command chose: a list of 0-based indices, or `null` for all tracks (the default, and after a command without `audio_tracks`). |
| `audio_track_info` | Per player with `audio` on, keyed by block id (`{}` when none has): `{"count": n, "labels": [...]}`, the audio tracks the player found in the latest segment it decoded with audio. `labels` has one entry per track, `null` where the source gives none. Which track is which: for a TAMS source whose container is MPEG-TS, the source's `flow_collection` is read once and track `k` is the audio member whose `container_mapping.format_track_index` is `k` (a member without one is the track of its place among the audio members), found on the demuxer pad that carries the member's MPEG-TS PID, whatever order the pads are added in. The label is the member's `role`, unless that is `audio-<k>`. With no `flow_collection` or no PID (and for local sources) the tracks are numbered by the order of the demuxer's audio pads, and a pad whose PID no member has is numbered by pad order after the others; each is logged once per source. Out of scope: recordings with `container=mp4`, where each essence is a flow of its own; their audio is numbered by pad order as before. `count` is 0 until a segment with audio has been decoded. Both fields are optional for a reader: an older server does not send them. |
| `audio_levels` | Per player with `audio` on, keyed by block id (`{}` when none has): `{"peak": [L, R], "rms": [L, R]}` in dBFS, floor -120, mono repeated. Of the audio actually pushed, so -120 whenever it is silent. `peak` is the loudest sample of the last tick, falling about 20 dB in 300 ms; `rms` is of the last tick. |
| `live_margin` | `{ms, source}`: `computed` (the edge's step + 400 ms, clamped to 800–3000 ms) or `set` (a property, or `live {margin_ms}`). The margin is how far behind the live edge the cursor sits. Where the group's times are real TAI (`time_domain` `tai`), the live edge is taken from the host's wall clock: the wall clock less the least lag any group of the same store has seen of its index behind it, less one segment. It is the same instant for every group of the store, so two flows (a program and a preview) that play live have the same cursor to within about 40 ms, however their index polls fall. The cursor follows that line smoothly: a change of the line (the shared lag moves at most 5 ms per second) or a drift of the clocks is closed at most 20 ms per second and not at all inside 20 ms, and a late poll holds the cursor at the end of the media the index has, then it goes on from there. It does not assume the recorder's clock equals this host's: a skew only changes the lag. Keep the margin at least one segment, so every group has the media at the cursor; with less, or while the index has nothing newer (the store is down), the cursor stays on the media the index has. Without real TAI the edge is the one the index knows. |
| `motion` | `cursor` (`at`, `frame`), `speed`, `live`, `cue`, `ramp` (`from`, `to`, `duration_ms`, `remaining_ms`). `null` until there is media. |
| `on_air` | The picture going out: `at`, `frame`, `behind_live_ms` (against `live_edge`, a sawtooth), `behind_live_estimate_ms` (against the estimate, smooth: the one to show), `age_ms` (only `tai`). `null` until a picture went out. |
| `range` | `start` (the earliest angle's start), `live_edge` (the end of what every angle has), `end` (the last any angle has; the cursor is clamped to `end − 1`), `live_edge_estimate` (the edge between the index's steps: smooth, updated every tick, never steps back, not even when `live_edge` does, e.g. an angle with less media comes; it then holds until the edge passes it), `growing`. Instants, not floored to frames. |
| `angles[]` | Per angle: `block`, `source` (without credentials), `pending_source` (the source it is switching to, else `null`), `ready`, `fps`, `frame_rate_missing`, `offset_ms`, `extent`, `available_from` (an instant: where the angle's buffer starts now, the first media the store still has; it moves later as the store deletes old media, and nothing before it can be shown; `null` until the extent is known), `shown` (the source frame going out, at its own time: a source that restarts can change its frame phase), `in_sync` (the last tick found the frame that holds the group time), `in_gap`, `gaps`, `held_frames` (offline export: one entry per segment that gave fewer frames than its timerange, `at` the first held frame and `frames` the output frames held; read it before stopping the export flow). |
| `queue` | `clip_ref` (the `client_ref` of the clip the group holds as its cue, from `cue` or the queue, else `null`), `waiting` (clips queued). |

`gaps` are holes in the recording, each with `duration_ms`. A hole is reported once the index has listed it from the media before it to the media after it, so a long hole is one gap. Seams shorter than one frame period are not gaps; a single missing frame is. `in_gap` is the hole the group time is in: the angle shows the last frame before it.

### Diagnostics

`GET .../diagnostics` (and `{"type": "diagnostics"}` with `?diagnostics=1`) gives the engine's figures: the host clock, command-to-push latency, the live edge's step, age and when it last stepped, and per angle the decoder and its workers, decode times and the latest decodes, fetches, `gone_segments` (segments a fetch found deleted from the store by retention: not fetch errors, not retried), cache, `decoded_budget_mb` (the budget the player uses now, see [Decoded budget](#decoded-budget)), `pictures` (decoded pictures stored), `pool_buffers` (picture buffers in the open decoders' pools; 0 where pictures are copied) and `spare_buffers` (those that hold no picture of the player), `closed_pool_buffers` (picture buffers of closed decoders' pools that still exist, not in `pool_buffers`), `closed_spare_buffers` (those of them that hold no picture of the player) and `closed_pool_bytes` (their size), misses, late ticks, `transitions_given_up` (video transitions played as a cut, or part way, because their pictures were late; each also logs a warning that names the clip by its `client_ref`), the indexed ranges, and the bitstrip and burned-in time checks of test material.

## Player properties

Set in the flow, on each player. The group takes its value from its players as below.

| Property | Default | Group takes | Meaning |
|---|---|---|---|
| `live_margin_ms` | empty (computed) | the largest | Empty: the live edge's measured step + 400 ms, clamped to 800–3000 ms. Set: used as is. `live {margin_ms}` overrides it for the run (the built-in pages send one only when the operator picks a margin). The margin also governs `end_action: live`, `caught_up` and `edge_moved`. |
| `follow_live` | `true` | `false` if any is `false` | See the table above. |
| `jog_grid` | `source` | `source` if any is `source` | The grid `jog` steps on. |
| `start_mode` | `paused` | the first player's | `paused` (and `first`): paused at `range.start`. `live`: live as soon as the group is ready, unless a command came first. |
| `audio_out_tracks` | `0` | per player | 0–8. `0`: the one summed `audio_out`. `N > 0`: also the pads `audio_out_0` … `audio_out_<N-1>` (see [Track pads](#track-pads)). Needs `audio` on; not with `pacing=offline`. Feature `audio_out_tracks`. |
| `offset_ms` | `0` | per angle | Trim, within ±86400000 (a day): the angle's media moves this far on the group's axis, positive later. For cameras without a common time, or to adjust one. The times in the store do not change. Deprecated in favour of the flow's [source offsets](#source-offsets), which win for a listed source; this is the fallback for any other. |

### Track pads

With `audio` on and `audio_out_tracks = N`, the player has `audio_out` and `N` more audio pads. `audio_out` stays the sum of the selected tracks. Pad `audio_out_<k>` carries the source's audio track `k` alone, at unity and without the sum's limiter, as 48 kHz stereo F32: a mono track is the same signal on both channels, a track with more channels is downmixed. The caps of a pad never change.

A track never moves to another pad:

- a track left out of the `audio` command's `audio_tracks` is silence on its pad;
- a source with fewer than `N` tracks gives silence on the pads it has no track for, also after a source switch;
- tracks from `N` up have no pad (logged once per source); they are still in `audio_out` when selected.

Each pad is heard as `audio_out` is: only with the audio switch on and the group playing forward at exactly 1x, with the same short fades.

#### Track pads on the Strip Switcher

The Strip Switcher block (`builtin.strip_switcher`), with `audio` on, has the same property `audio_out_tracks` (0–8, default 0). `0`: the pads `audio_in_<i>` per input, `audio_pgm_out` and, with `buses = 2`, `audio_prv_out`. `N > 0`: also, for `k` from 0 to `N-1`, the pads `audio_in_<i>_<k>` per input and `audio_pgm_out_<k>` and `audio_prv_out_<k>` (two buses) per bus. It needs `audio` on.

- Wire a player's `audio_out` to `audio_in_<i>` and its `audio_out_<k>` to `audio_in_<i>_<k>`. The switcher does not mix, so `audio_pgm_out` is the sum of the tracks because the player's `audio_out` is.
- A cut (`program`, `preview`) moves the summed pad and every track pad of that bus together with the picture. The switcher adds no fade.
- The track pads are stereo F32 at the block's `audio_rate` (48 kHz by default), and their caps do not change on a cut.
- An unlinked `audio_in_<i>_<k>` is like an unlinked `audio_in_<i>`: while input `i` is on a bus, that output has a gap.

## Offline export: video transitions

With `pacing=offline`, an item of the `clips` property can say how the picture goes from the clip before it into this one. It is set apart from the audio `transition`. Real-time play (`cue`, `cue_next`) takes them too, see [Video transitions](#video-transitions). Code is the source of truth: this may have drifted.

```json
[
  {"in": "1800000001:0", "out": "1800000005:0", "video_fade_in": {"duration_ms": 500}},
  {"in": "1800000010:0", "out": "1800000014:0",
   "video_transition": {"type": "mix", "duration_ms": 400},
   "video_fade_out": {"duration_ms": 500, "color": "#000000"}}
]
```

| `video_transition` field | Default | Values |
|---|---|---|
| `type` | required | `cut`: the picture changes at the boundary. `mix`: a dissolve. `wipe`: the incoming clip is revealed behind a moving edge. `fade_in`: the outgoing clip stops at the start, the incoming one fades in from the colour. `fade_out`: the outgoing clip fades to the colour, the incoming one is shown from the end. `v_fade`: to the colour in the first half, from it in the second. |
| `duration_ms` | `0` | 0 to 2000, rounded to whole output frames. Less than one frame is a cut. |
| `alignment` | `centred` | `centred`, `start` or `end` on the clip boundary. |
| `curve` | `linear` | `linear`. |
| `color` | `#000000` | `#RRGGBB`, for `fade_in`, `fade_out` and `v_fade`. |
| `direction` | `left_to_right` | `left_to_right` or `right_to_left`, for `wipe`. |

`video_fade_in` (first item) and `video_fade_out` (last item) take `duration_ms` (0 to 2000) and `color`. On other items they are not used. A value outside the limits, or an unknown field, refuses the flow when it is built.

- The clips' times, the number of output frames, the audio and the events are the same as without.
- The outgoing clip goes on past its `out`, and the incoming clip starts before its `in`, when the transition needs it. Where the recording has less, the transition is shortened; with none it is a cut.
- A transition never starts before the one before it has ended: the later one is shortened. `video_fade_out` likewise waits for a fade-in or transition still running, so on a short clip it is shortened.
- Between clips of different picture sizes (`layout_changes` on) the output keeps the outgoing clip's size for the whole transition. The incoming picture is scaled into it with its proportions kept and black borders, and the output changes to the incoming clip's size on the first frame after the transition. Interlaced pictures of different sizes cut.
- Frames in system memory are blended on the CPU, frames in GL or CUDA memory in GL.

## Offline export: audio transitions

With `pacing=offline` and `audio` on, an item of the `clips` property can say how the audio goes from the clip before it into this one. Real-time play (`cue`, `cue_next`) takes them too, see [Audio transitions](#audio-transitions).

```json
[
  {"in": "1800000001:0", "out": "1800000005:0", "fade_in_ms": 500},
  {"in": "1800000010:0", "out": "1800000014:0", "source": "cam_b",
   "transition": {"type": "mix", "duration_ms": 200}, "fade_out_ms": 500}
]
```

| `transition` field | Default | Values |
|---|---|---|
| `type` | required | `cut`: the sound switches at once. `mix`: both clips fade over the whole duration. `fade_in`: the outgoing clip stops at the start, the incoming one fades in. `fade_out`: the outgoing clip fades out, the incoming one starts at the end. `v_fade`: out to silence in the first half, in during the second. |
| `duration_ms` | `0` | 0 to 2000. `0` is a cut. Not used by `cut`. |
| `alignment` | `centred` | `centred` on the boundary (the moment the picture changes), `start` at it, or `end` at it. Not used by `cut`. |
| `offset_ms` | `0` | -2000 to 2000: moves the transition earlier (negative) or later (positive). |
| `curve` | `equal_power` | `equal_power` or `linear`, for `mix`; the other types fade linearly. |

`fade_in_ms` and `fade_out_ms` are 0 to 2000, linear. A value outside the limits, or an unknown field, refuses the flow when it is built.

- Durations and offsets are in output time, whatever the clips' speeds.
- A cut keeps the 5 ms fade, so it does not click. A clip without `transition` is joined as before.
- The outgoing clip's audio goes on past its `out`, and the incoming clip's starts before its `in`, when the transition needs it. Where the recording has less, the transition is shortened.
- A transition never starts before the one before it has ended, or before its outgoing clip starts: the later one is shortened.
- The last item's fade-out is shortened the same way, but keeps at least 5 ms (or `fade_out_ms`, if that is less), so the export ends in silence.
- A clip not at 1x is silent: the other clip fades to or from silence.
- Each clip keeps its own `source` and `audio_tracks` during a mix. The mix goes through the peak limiter of `audio_out`, so it stays within full scale.
- A `transition` on the first item is not used. `fade_in_ms` is used on the first item only and `fade_out_ms` on the last only.
- The pictures, the clips' start times and the length of the export do not change.

## Examples

```sh
G=http://localhost:8080/api/replay/$FLOW/r1

# Replay the last 8 s at 50 %, in one step
curl -XPOST $G/command -H 'content-type: application/json' \
  -d '{"cmd":"seek","to":{"from_live_ms":8000},"speed":0.5}'

# Cue a clip by its stored times and play it at 50 %; it freezes on its last frame
curl -XPOST $G/command -H 'content-type: application/json' \
  -d '{"cmd":"cue","in":{"t":"1795526557000000000"},"out":{"t":"1795526563000000000"},"client_ref":"clip-17"}'
curl -XPOST $G/command -H 'content-type: application/json' -d '{"cmd":"play","speed":0.5,"client_ref":"clip-17"}'

# Play to a point, then go live
curl -XPOST $G/command -H 'content-type: application/json' \
  -d '{"cmd":"play","until":{"from_live_ms":2000},"end_action":"live"}'

# Cue a clip from another camera on the group's only player, then play it
curl -XPOST $G/command -H 'content-type: application/json' \
  -d '{"cmd":"cue","in":{"t":"1795526557000000000"},"out":{"t":"1795526563000000000"},"source":"tams+https://gateway.example.com/flows/<cam2>","client_ref":"clip-18"}'

# A playlist: play clip 18, then clip 19 from camera 2 at half speed right after it
curl -XPOST $G/command -H 'content-type: application/json' \
  -d '{"cmd":"cue","in":{"t":"1795526557000000000"},"out":{"t":"1795526563000000000"},"client_ref":"clip-18"}'
curl -XPOST $G/command -H 'content-type: application/json' -d '{"cmd":"play"}'
curl -XPOST $G/command -H 'content-type: application/json' \
  -d '{"cmd":"cue_next","in":{"t":"1795526570000000000"},"out":{"t":"1795526574000000000"},"speed":0.5,"source":"tams+https://gateway.example.com/flows/<cam2>","client_ref":"clip-19"}'

# Camera 2 runs 2.5 s late: move it on every player that shows it
curl -XPATCH http://localhost:8080/api/flows/$FLOW/source-offsets -H 'content-type: application/json' \
  -d '{"offsets_ms":{"<cam2>":2500}}'

# Review mode: never go live by itself
curl -XPOST $G/command -H 'content-type: application/json' -d '{"cmd":"follow_live","on":false}'

# Ease from 1x to 25 % over 800 ms
curl -XPOST $G/command -H 'content-type: application/json' -d '{"cmd":"ramp","to":0.25,"duration_ms":800}'

# Mark what is on air, or 2 s ago
curl -XPOST $G/command -H 'content-type: application/json' -d '{"cmd":"mark","label":"goal"}'
curl -XPOST $G/command -H 'content-type: application/json' -d '{"cmd":"mark","at":{"rel_ms":-2000}}'
```

Over the WebSocket, send the same objects with a `seq`: `{"cmd":"jog","frames":-1,"seq":12}`.
