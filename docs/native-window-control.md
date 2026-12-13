# Native window control

`weldctl` exposes the running compositor's managed-window inventory through CLI,
public JSON-RPC and stdio MCP. Windows include occupied applications and
vacant persistent slots. The standard nested and DRM assemblies publish the same
domain-owned inventory used by Sway IPC.

## Commands

Build Weld and the control executable in the usual development shell, then
restart Weld:

```sh
cargo build --locked -p weldwm -p weld-control --bins
weldctl --session weld-0 window list
weldctl --session weld-0 window list --json
weldctl --session weld-0 window get 0 --json
weldctl --session weld-0 window wait --after 1 --timeout-ms 5000 --json
```

Use an ID/revision from your own listing. Window, workspace and output IDs are
opaque strings belonging to the running host. `desktop_slot` uses logical compositor
coordinates and includes decoration. `application_viewport` reports the controlled
app's independent logical dimensions, capture pixel dimensions and `pixel_scale`.
Input uses `window_local_logical` coordinates; divide a capture pixel position by
the corresponding pixel scale to obtain an input position. The viewport becomes
available after the first controlled frame arrives.

Listings include application labels, occupancy, focus, visibility and floating
state. `control` is a random eight-character ID for the current application
incarnation, such as `k7Qm2xNp`. IDs are collision-checked and never reused within
the running session. `control_key`, such as `w12`, is a slot shorthand that resolves
to its current control ID. `capabilities` lists enabled permissions.

`window resolve w12 --json` resolves a copied shorthand. Operations accept either
form in their `control` argument. An incarnation ID fails after replacement;
using a shorthand deliberately follows the slot's current authorized occupant.
Empty persistent slots retain their shorthand and report that they are waiting
for an application. Resolution occurs once per request; queued operations remain
bound to the resolved incarnation and are cancelled when it retires.

## Force-close a client by clicking a window

Run `weldctl kill` on the local desktop. The cursor becomes a crosshair.
Left-click the application's content or frame to disconnect its display client.
Escape or right-click cancels. Clicking the desktop or a panel ends selection
without closing an application.

All windows sharing the selected Wayland or X11 connection close, and unsaved
work can be lost. Other XWayland clients keep running. Weld sends no process
signal, so background processes can survive the disconnect. Use the window's
normal close action when the application should have a chance to save.

## Remote control and live peek

Enable control from the desktop using this Sway-config binding:

```text
bindsym $mod+Control+i weld control toggle
bindsym $mod+Control weld control interact hold
bindsym $mod+Control+o weld control interact toggle
```

The repository example includes it. Alternatively, select the managed window
from `window list` and grant control through the local administrative CLI:

```sh
weldctl --session weld-0 window control --id WINDOW_ID --enabled
weldctl --session weld-0 window list --json
```

Plain `window list` output includes `control=CONTROL_ID` beside each window ID;
`control=-` means the window has no active control grant. Copy the control ID into
`weldctl window peek --control CONTROL_ID` to show its local peek.

Controlled windows keep a header with View, Keyboard, Pointer, Resize, Interact,
Fit, Copy ID and Take back controls. Copy ID copies the stable shorthand for a
persistent slot and the incarnation ID for an ordinary window. It remains
available on vacant persistent slots. Clipboard delivery uses `wl-copy` against
the running Weld session; install `wl-clipboard` for this button.
Enabled permissions have an underline; disabled icons are
dimmed. Narrow frames show icons, and wider frames also show labels. The header
uses the configured title font and normal or persistent-window palette.

The local CLI can replace the enabled permissions (omitted flags disable them):

```sh
weldctl --session weld-0 window permissions --id WINDOW_ID --view --pointer
```

Changing permissions retires the previous handle and its held input, then issues
a fresh handle. The slot shorthand resolves to the new handle. Controllers using
an incarnation ID reconcile the inventory before continuing; requests
using the retired handle fail. The desktop peek remains visible when View is
disabled; that permission controls remote pixel capture and accessibility inspection.

Use the resulting `control` handle for operations:

```sh
weldctl --session weld-0 window resize --control CONTROL --width 1000 --height 700
weldctl --session weld-0 window scale --control CONTROL --factor 1.5
weldctl --session weld-0 window click --control CONTROL --x 100 --y 100 --button 272
weldctl --session weld-0 window press-key --control CONTROL --keycode 30
weldctl --session weld-0 window chord --control CONTROL --keycodes 29 --keycodes 30
weldctl --session weld-0 window scroll --control CONTROL --x 100 --y 100 --horizontal 0 --vertical 1 --wheel
weldctl --session weld-0 window capture CONTROL --json
weldctl --session weld-0 window control --id WINDOW_ID
```

The final command revokes control. `weldctl access revoke all` and the existing
`weld access revoke all` binding also revoke remote-control grants. After global revocation,
`weldctl access allow` explicitly enables new grants again.

One independent remote-control seat serves the granted windows. Operations preserve
the desktop's selected window. Keyboard codes are Linux evdev codes interpreted
through the configured host keymap. Pointer positions use window-local logical
coordinates; buttons accept names such as `left`, `right`, `middle`, or Linux
codes 272/273/274. Individual
`button` and `key` operations require matching release edges. Revocation releases
held input through the shared hoist relay.

`press-key` and `chord` validate the complete operation before dispatch. Chords
press in the supplied order and release in reverse order within one native batch.
They reject duplicate keys and keys already held through the low-level API.
Scroll positions are logical. With `--wheel`, deltas are wheel notches, including
fractional notches at v120 precision; otherwise they are logical pixels in one
completed finger gesture. Positive deltas scroll right/down. `scale` uses the shared
preferred-scale request, rounded to 1/120 units, under the Resize permission.
Omitting `--factor` restores the output's scale. Logical viewport size stays fixed;
capture metadata reports the application's actual raster density.

`type-text` types a complete Unicode string in one request through the controlled
keyboard seat:

```sh
weldctl --session weld-0 window type-text --control w6 --text 'Hello æøå 世界 🦀' --json
```

The equivalent MCP call is `window_input` with `control` and `actions:[["t",text]]`.
It requires Keyboard permission and remote input ownership. Each request accepts
1–4096 UTF-8 bytes; longer input can be split at character boundaries. Explicit
newlines press Enter and tabs press Tab. Other control characters are rejected,
and Enter is added only when requested. Release low-level remote key holds first.
The result is an ordinary input receipt usable with `capture-after`.

Native Wayland delivery uses Smithay's temporary Unicode keysym mappings in
batches of at most 247 characters, restoring the seat keymap and modifier state
after each batch. Clipboard selections remain untouched. Tests verify exact
received UTF-8 bytes in Foot and a GTK entry, including multi-batch strings.

XWayland text requests currently return an explicit unsupported error before
focus or input effects. In the GTK/X11 probe, rapid temporary keymap changes
were interpreted using the wrong mapping and could trigger shortcuts, including
closing the dialog. X11 requires a separate text delivery backend. Existing
key/chord operations remain available for X11.

### Input sequences

`window_input` runs a compact array of action rows in one call:

```json
{
  "control": "w6",
  "actions": [["p",59], ["p",14], ["p",57], ["p",57], ["d",[29,30]], ["w",150], ["u",[30,29]]],
  "key_hold_ms": 50,
  "key_interval_ms": 80
}
```

CLI equivalent:

```sh
weldctl --session weld-0 window input --params-json '{"control":"w6","actions":[["t","hello"],["p","Return"]],"typing_interval_ms":25}' --json
```

| Row | Behavior |
| --- | --- |
| `["p", keys, hold_ms?, gap_ms?]` | Press keys together, hold, then release in reverse order. |
| `["d", keys, gap_ms?]` | Press and keep keys held across subsequent rows. |
| `["u", keys, gap_ms?]` | Release keys in the supplied order. |
| `["w", milliseconds]` | Pause without sending input. |
| `["t", "text"]` | Type literal Unicode text. |
| `["at", milliseconds]` | Wait until an offset from sequence start, or recording start in `record-input`. |
| `["m", x, y, duration_ms?, easing?]` | Move from the current remote position. Zero/omitted duration jumps directly. Easing: `linear` (default), `ease_in`, `ease_out`, `ease_in_out`. |
| `["b", button, pressed]` | Press/release a named or Linux pointer button (`middle` or 274, for example). |
| `["click", button, count?, interval_ms?]` | Complete clicks at the current pointer position. |
| `["wheel", horizontal, vertical, count?, interval_ms?]` | Wheel events at the current pointer position, in notches per event. |
| `["scroll", horizontal, vertical, count?, interval_ms?]` | Completed finger gestures at the current pointer position, in logical pixels per gesture. |

`keys` is an evdev number, an XKB name, or a list of up to 16 of either.
Grouped transitions are queued in one native batch with one timestamp.
Click/scroll repetition defaults to `count=1`, `interval_ms=0`. Count is 1–1000;
the interval is the gap between events, with no trailing gap. Positive scroll
amounts move right/down. Five separate downward wheel ticks are
`["wheel",0,1,5,50]`; a single 300-pixel gesture is `["scroll",0,300]`.
Establish a pointer position with `["m",x,y]` first. Middle-button dragging uses
`["b","middle",true]`, movement, and `["b","middle",false]`.
The complete plan is validated before dispatch, including repetition limits,
button balance and the existing 25-second timing budget. Expanded plans are
limited to 4096 steps. Interruption cancels remaining repeats. A partially
executed repeated row does not count as a completed action.

The easing curves are quadratic ease-in/out/in-out; the default remains linear.
Movement samples elapsed time rather than replaying missed samples, and lands
exactly on its endpoint after a stall. For example:

```json
[["m",20,20],["m",200,100,600,"ease_in_out"],["click","middle"],["wheel",0,-1,5,50]]
```

The same rows work in `input` and `record_input`. Standalone `pointer` accepts
`--duration-ms 600 --easing ease_in_out` after an initial immediate positioning call.
It uses the same movement scheduler. Standalone `click` and `scroll`
also accept `--count` and `--interval-ms`; repetitions use the same native sequence
scheduler. Single events still use the immediate dispatcher, including when a
modifier is already held. Repeated actions can use a retained modifier or place
modifier down/up rows inside the same input sequence.

Omitted or `null` timing fields use the global defaults; explicit zero overrides
them. For example `["p",57,100,250]` holds Space for 100 ms, then pauses 250 ms.
For games that poll keyboard state once per frame, use a nonzero hold duration.

All actions are validated before execution, including native key-name resolution
and text-backend eligibility. Named keys use XKB names, with aliases `Control`/
`Ctrl`, `Shift`, `Alt`, `Super`, `Enter` and `Backspace`. Keys resolve through the
controller's configured layout at admission, so Caps/Ctrl remapping is respected.
Chord modifiers are explicit; use text strings for exact character casing.
Key-only sequences also work with XWayland.

Global `key_hold_ms`, `key_interval_ms` and `typing_interval_ms` default to zero
and accept 0–1000 ms. The typing interval applies between Unicode scalar values
within each text row. Hold time starts after the down effects are acknowledged;
the key interval follows each completed key row, including the final one.
There are at most 64 rows and 4096 combined UTF-8 text bytes, with at most 25
seconds of planned holds, gaps and waits. Per-row timings may use that budget.
The host schedules steps through native deadlines with a 30-second request
deadline. A delayed host resumes from the current acknowledgement time,
preserving spacing. `type-text` uses this executor at zero interval.

New downs and ups must balance within a sequence unless `keep_pressed:true` is
explicitly supplied. Retained keys/buttons are scoped to the controlled window
and remain held across subsequent calls until an explicit up action. Later moves,
scrolls and captures do not require repeating the flag. Duplicate downs, unmatched
ups, clicks/presses of already-held buttons/keys and text while keys are held are
rejected before input is sent, including aliases that resolve to the same key.
Timeout or interruption of a running sequence, local takeover, revocation and
window retirement release retained input. A malformed new request emits no input
and leaves a previously authorized hold intact.

For example, start a middle-button drag with
`{"actions":[["m",20,20],["b","middle",true]],"keep_pressed":true}`,
continue with `{"actions":[["m",200,100,600,"ease_in_out"]]}`, then release with
`{"actions":[["b","middle",false]]}`. Keyboard modifiers use the same mechanism,
with `d` and `u` rows. The flag is also available in `record_input`'s input options
and as `weldctl window input --keep-pressed true`.
 Start with an immediate
`m` row to establish a position before a smooth move or button event. All pointer
targets are validated against the full application's logical viewport before
any action runs. Smooth motion samples at most every eight milliseconds and
skips obsolete intermediate positions after a host stall. Pointer-only plans
require Pointer permission; keyboard rows require Keyboard permission.

Absolute offsets must follow the planned end of preceding actions. At runtime,
late actions remain ordered; holds and relative waits retain their requested
duration. `action_times_ms` reports actual acknowledged completion offsets for
each completed row, including waits, so callers can compare input with pixels.

The response reports `complete`, `completed_actions`, `typed_characters`, the last
`receipt`, and an optional `error`. Counts describe the prefix acknowledged by the
relay. `in_flight` marks a dispatched step whose completion is uncertain; inspect
the app before retrying interrupted work. Revocation, local takeover, replacement
or expiry stops remaining actions and retires held remote input. A timed press
counts as completed after release; a wait counts after its deadline. The request retains its original occupant
even when addressed through a persistent-slot shorthand.

One sequence owns the remote controller at a time. Other remote mutations return
a busy error while it runs; inventory and capture remain available. Application
reactions are asynchronous: split the sequence and inspect/wait when a step opens
a dialog or otherwise changes the intended input target. A successful final
receipt can be used with `capture-after`.

### Local interaction

The desktop frame initially remains a live, read-only peek. Hold the configured
modifier chord to use the focused window locally, or use the toggle binding to
keep local keyboard and pointer input enabled after releasing the chord. The
header shows **Local interaction** while takeover is active. The **Interact**
button toggles sustained local interaction and highlights whenever local input
is active, including while holding the configured chord. Its modifiers are
consumed for application input and window-manager pointer shortcuts. The native
relay releases remote holds before local input activates; queued remote input
from an earlier ownership epoch is rejected. Remote capture remains available.

Blocked application content shows the cursor theme's **Not allowed** shape;
header controls and shell resize handles keep their own cursors. Ending local
interaction releases that surface's held keys and buttons, cancels touch,
gestures and finger scrolling, and sends pointer leave. Late physical release
events are consumed before routing input to another window. Other windows and
remote controllers retain their input state.

The controller configures the app's
viewport independently; moving or resizing the desktop frame changes only the
peek. Content stays at its natural logical size, anchored at the upper left and
clipped to the frame. Taking back control restores desktop input and resizing.
The header's **Fit** button sends a one-time application resize to the frame's
current content area, excluding borders and the titlebar. Later frame changes
continue to resize only the peek.
Scale-to-fit remains a later presentation improvement.

Grants expire on unmapping, occupant replacement, revocation or session exit.
Persistent slots retain their in-memory permission policy and control header
while empty. Permissions remain editable alongside the existing waiting
placeholder; a matching replacement automatically gets a fresh handle with
those permissions. Taking back control or globally revoking access clears the
remembered authorization. Restarting Weld also clears it. Ordinary managed
local application windows are eligible; hoisted windows must first be reclaimed.

Input and viewport operations return a receipt with `sequence`,
`stage: "effects_queued"` and the retained `frame_revision` at that boundary.
The native relay has handed off its effects; application processing follows
asynchronously. `capture` reads the latest retained composition. `capture-after`
waits for a composition revision newer than the receipt's checkpoint, then performs
the synchronized readback. Its deadline includes waiting and readback, and accepts
1–5000 milliseconds. A static app that produces no new frame times out. Animations
can produce an unrelated frame first, so callers still check the intended UI result
in the pixels. Frame revisions describe retained composition; inventory revisions
describe managed-window metadata.

Captures include contained popups and use a 64 MiB readback budget. At most four
captures/waits and 64 queued native operations are retained. The most recent 128
checkpoints per controlled application are available. Retired or expired checkpoints
fail explicitly. Expired operations fail, and callers must not automatically retry
uncertain input.

### Requesting local handoff

An agent with an existing control ID can call `window_request_control` with
`{"control":"CONTROL_ID"}`. The call waits for remote input availability for up
to 30 seconds, returning immediately when the local user releases interaction.
`timeout_ms` selects a shorter wait (1–30000 ms). The CLI uses the same path:

```sh
weldctl window request-control --control CONTROL_ID --timeout-ms 30000
```

While waiting, **Interact** has a red border, background accent and icon/text.
The user hands over with the normal interaction toggle or by releasing the quick
interaction chord. The request preserves permissions, focus and viewport ownership.
An already-available grant returns immediately. Each window accepts one pending
wait; duplicate requests return a busy error.

Timeout, revocation, permission/grant replacement or window destruction ends the
wait and clears the indicator. Persistent-slot shorthands resolve once to the
current control incarnation. Expiry wakes the compositor for cleanup; idle
requests use no repaint timer. All subsequent input retains the normal live
permission and ownership checks. While pending, the request contributes window
urgency: borders and tabs use `client.urgent`, and Waybar's `ext/workspaces`
receives the workspace's urgent state. Focusing the window preserves this request;
handoff, timeout, cancellation or revocation retires its attention claim.

## Focus reporting

Window results distinguish `desktop_focused` (local desktop selection) from
`remote_keyboard_target` (the remote-control adapter's logical keyboard target).
The latter is sampled live when listing or finding windows, like viewport metrics.
Clicks and keyboard operations select that target; pointer motion alone leaves
it unchanged. Local takeover, revoked/replaced grants and focus retirement clear
it. Resuming remote input requires a new focusing operation.

Logical controller routing can coexist with desktop selection on another window.
Application-visible activation also depends on native seat binding and single-seat
compatibility routing. Inventory revisions track desktop state; live routing fields
are sampled independently of the inventory's change-wait revision.

## Native testing loop

For automatic authorization, use `weldctl run --control --owner agent --headless -- PROGRAM ...`
and resolve its receipt with `window find --launch-id ID --json`. `window peek`
shows or hides its local frame. See [Native application launch](native-launch.md)
for workspace placement, persistent-slot matching and socket lifetime.

Launch one app through `weldctl launch -- PROGRAM ...`, then resolve it with
`window find --app-id APP_ID --occupied true --json`. Obtain local authorization
through the header or `window control`, and retain the copied shorthand for a
persistent slot. Use `window resolve` to inspect its current permissions and viewport.

```sh
receipt=$(weldctl --session weld-0 window click --control w12 --x 100 --y 100 --button 272 --json)
sequence=$(printf '%s' "$receipt" | jq -r .sequence)
weldctl --session weld-0 window capture-after --control w12 --sequence "$sequence" --timeout-ms 3000 --json
```

Check the resulting pixels, use `press-key`/`chord` to test keyboard behavior, then
resize the logical viewport or request a rendering scale and inspect the next
capture. After rebuilding an app, `window resolve w12` returns its fresh control
ID when the replacement occupies the remembered slot. A preceding incarnation's
input checkpoint is retired along with it.

`wait` returns the latest inventory after its revision changes. Unchanged
publication preserves the revision. Timeouts are errors and range from 1 to
20,000 milliseconds. Publications coalesce; callers reconcile the returned
snapshot. Host shutdown wakes pending waits. Plain headless hosting reports that
window management is unavailable.

## Public JSON responses

MCP tool results, JSON-RPC result payloads and CLI JSON output omit null-valued
optional object fields recursively. Missing values do not remove positional array
entries; `false`, zero, empty strings, arrays and objects remain. JSON-RPC envelopes
retain required fields such as a null request ID. The native binary contract and
stored JSON files retain their existing representations.

## Schemas and generated interfaces

The implementation pins `server-less` at
`885c740e772edf98719cccf74fe5867b3fbcbb63` with CLI, JSON-RPC, MCP and JSON Schema
features. The service owns queries over an owned snapshot. A shared Rust
`tarpc::service` contract generates the internal client and server interfaces;
public adapters make typed calls through that client. `server-less` generates
the public CLI, JSON-RPC and MCP interfaces. Schemars derives field-level schemas
from the wire types, including recording options and compact input rows.

```sh
weldctl --session weld-0 window get --output-schema
weldctl --session weld-0 window get --input-schema
weldctl --session weld-0 window --manual --json
```

The last command exports a method-keyed catalogue containing descriptions,
input schemas and output schemas. These commands work without a running host.

The private same-user Unix socket carries bounded tarpc/MessagePack messages.
Its request limit is 64 KiB and its response limit is 96 MiB. Socket credentials,
private directory ownership and bounded connection admission remain enforced.
Service workers handle blocking native operations and supervise private
media children for inspection.
Build/install Weld and `weldctl` together when changing this private contract.

For a public JSON-RPC request or batch, send JSON to `weldctl rpc` on stdin:

```sh
printf '%s' '{"jsonrpc":"2.0","id":"example","method":"get","params":{"id":"0"}}' | weldctl --session weld-0 rpc
```

The response is ordinary JSON-RPC with the matching result/error and ID.
The adapter translates it into a typed internal call.

Upstream's current OpenRPC generator uses syntactic type inference and emits
generic object schemas for custom types. It also camel-cases names independently
of the RPC dispatcher. The validated schema path here uses its Schemars-backed
CLI output. MCP's generated input schemas cover the simple string/integer
parameters used by this service; structured recording and input parameters use
their Schemars-derived definitions.

## Window recordings

`record` retains every composed update offered to the shared streaming encoder,
including the initial retained frame. AV1 is the default; H.264 is selectable.
Source composition, native buffer ownership, encoder workers, pacing and
backpressure use the existing encoded-hoist implementation. Encoder saturation
or pacing can coalesce updates; completed recordings report that count alongside
the number of submitted updates and encoded frames. `dropped_frames` is omitted
until the encoder drains. The timeline describes updates observed by the
recording consumer, which may already reflect upstream commit coalescing.

Each recording has its own [encoder process](media-workers.md). If it exits
unexpectedly, the recording reports `failed`. Start a new recording to retry.
Check what input already reached the application before repeating a combined
recording and input request. The nested regression check
`uv run check-window-recording --worker-failure` exercises a forced encoder
exit during concurrent recordings.

```sh
weldctl window record --control w12 --options '{"duration_ms":700}' --json
weldctl window recording-info --recording RECORDING_ID --include-frames true --json
weldctl window recording-sheet --recording RECORDING_ID --options '{"frames":10,"width":1500,"height":400}' --output sheet.png
weldctl window recording-frame --recording RECORDING_ID --options '{"at_ms":350}' --output frame.png
weldctl window recording-export --recording RECORDING_ID --output clip.mkv
weldctl window recording-release --recording RECORDING_ID
```

The MCP equivalents are `window_record`, `window_recording_info`,
`window_recording_frame`, `window_recording_sheet`, `window_recording_export`
and `window_recording_release`. Frame and sheet calls return PNG image content
directly. `record` waits for completion by default; `wait:false` returns the ID
immediately so other input calls can execute during recording. Completion waits
are notification-driven. Status queries default to summary metadata; request
`include_frames:true` for the full observed timestamp/revision timeline.

### Recording with input

`window_record_input` / `weldctl window record-input` admits a recording and
input plan together. Key-name resolution, permission checks, button/key balance,
viewport bounds and the planned duration are validated before recording or input
begins. Recording admission establishes the shared monotonic time zero, including
when `after_sequence` waits for a newer frame. The call waits for input and recording
completion and returns `{recording, input}`. The recording ID works with the same
frame, sheet, export and release tools.

```sh
weldctl window record-input --control w12 \
  --options '{"duration_ms":1000}' \
  --input '{"actions":[["m",20,20],["at",100],["b",272,true],["m",200,100,300],["b",272,false],["at",700],["p","Return",40,0]]}' --json
```

`input` also accepts `typing_interval_ms`, `key_interval_ms` and `key_hold_ms`.
The plan must end before the recording duration; leave a tail for application
rendering. Input stops at that deadline if host/app delivery ran late. Local
takeover, revocation, replacement, recording failure or release stops remaining
input and retires held keys/buttons. Partial input progress remains explicit;
inspect it before retrying. The recording contains application surfaces and contained popups. Cursor capture
is off by default. Set `include_cursor:true` in recording options to bake the
controller cursor into the video, extracted frames and sheets. Snapshot `capture`
and `capture_after` calls accept the same opt-in flag. The cursor follows the
controller's window-local position, client shape/image and hotspot, including
popup routing and application-requested hiding. This is the controller cursor,
not the physical desktop pointer.

During an active recording, `recording_cursor(recording, include_cursor)` changes
the overlay for subsequent frames. It does not affect application input, cursor
appearance policy or mouse locking. Cursor-only changes generate recording frames
even without a new application commit; those frames retain the client revision.
Disabling capture or application hiding removes the overlay, and unchanged/hidden
cursor motion does not repeatedly encode identical frames.

`record_input` retains each delivered input row with its original action index,
compact action data, first acknowledgement time, last acknowledgement time,
completion flag and last acknowledged client revision. Times use the recording
clock. Repeated/interpolated steps update the same row; waits are timing controls,
not delivered input events. Partially delivered rows remain marked incomplete.
These acknowledgements establish delivery, not proof that the application reacted.
Use `recording_info(..., include_events:true)` to retrieve this bounded timeline;
ordinary status replies carry only `event_count`.

Contact sheets can use `events:{indices:[2,4],offset_ms:40}` instead of uniform
sampling. Omit `indices` to select all delivered rows. Each selected tile samples
the latest frame at or before the event's last acknowledgement plus the offset;
negative offsets request earlier frames, and timestamps clamp to the clip bounds.
Set `anchor:"start"` to offset from the first acknowledgement; the default `"end"`
uses the last one. This distinguishes before/after a long movement or held key.
Tile metadata includes both requested and actual frame times and the event.
`frames` applies only to uniform sampling, and event selection cannot also specify
`start_ms`/`end_ms`.

Optional `labels:true` prints frame index, timestamp and selected event in a gutter.
`captions:["Before drag","After drag"]` adds one agent-written note per selected
tile. Captions are single lines, up to 200 characters each and 16 KiB combined;
long text is clipped to its cell while the full caption remains in metadata.
Gutters are part of the requested total dimensions and never cover captured pixels.
The returned tile rectangles identify image pixels only; `gutter` identifies text.

```sh
weldctl window recording-info --recording ID --include-events true --json
weldctl window recording-sheet --recording ID --options '{"events":{"indices":[2,4],"offset_ms":40},"labels":true,"captions":["Pointer positioned","Drag completed"],"width":640,"height":240}' --output recordings/events.png
weldctl window recording-cursor --recording ID --include-cursor
```

Recording options accept `region:{x,y,width,height}` in original window-local
logical coordinates, `codec:"av1"|"h264"`, and `after_sequence` to start with
a commit newer than an existing input checkpoint. Checkpoint waits use the
ordinary five-second request bound. A crop is composed before encoding. The
recorded rectangle and pixel dimensions stay fixed; shrinking the application
past that rectangle fails the recording explicitly.

Contact sheets accept `start_ms`/`end_ms`, `frames`, combined `width`/`height`,
and an optional `region` contained in the recorded logical rectangle. Tiles
are ordered left-to-right, top-to-bottom and preserve proportions with
letterboxing. Metadata gives each tile's image rectangle, actual observation
timestamp and original frame revision. Time sampling chooses the most recent
recorded frame at or before each requested time and retains repeated tiles
during static intervals. Single frames accept either `index` or `at_ms`.
Inspection begins decoding at the preceding keyframe. Export remuxes the
original compressed packets and observation timestamps into Matroska.
Inspection crops hardware-coded padding to the visible recording extent;
Matroska export carries the corresponding frame-cropping metadata.

Current resource bounds are four retained recordings, ten minutes per recording
(`duration_ms` from 1 through 600000), 144,001 observed updates (240 Hz plus the
initial frame), 2 GiB of encoded data per recording, and 16 megapixels
per encoded frame. Inspection allows two concurrent workers, up to 100 tiles,
and combined image dimensions up to 4096×4096. Encoder capability errors remain
explicit. These are service resource budgets; frame and tile counts are separate.

Each recording retains its original occupant's View permission. Revocation,
replacement and explicit release invalidate access, including an inspection
already in progress. A 30-minute idle lease starts again when capture completes
(or fails) and is renewed by inspection/status requests. Expired entries are
removed on host deadlines, even without further requests. Encoded packets are
spooled to anonymous temporary files on a bounded storage worker; the host thread
does not write packets to disk. Slow storage applies encoder backpressure, and
completion waits for pending writes. These files and cached Matroska exports are
reclaimed on release/expiry or process exit; they do not survive a restart.
Temporary storage uses the process's temporary directory, so its filesystem
capacity still applies. Export transfers use 1 MiB chunks rather than loading the
entire video into one RPC response. Waiting recording calls allow the requested
duration plus admission/drain time. Sparse contact sheets decode only the
keyframe ranges containing their selected tiles. Explicit
PNG/video exports are user-owned files and survive lease expiry; exports refuse
to overwrite an existing path. Choose a persistent, disk-backed directory for
`recording_export`, such as a project's `recordings/` directory. Do not export to
`/tmp` or any tmpfs location: tmpfs is RAM-backed, so a large exported video consumes
RAM. This guidance is included in the tool's generated MCP/CLI documentation.

### Recording usability follow-ups

Early user-reported Artboard validation on 2026-11-01 exercised smooth movement,
timed clicks, drag cancellation, cropping and background recording with the
preview hidden. Three recordings completed with zero reported dropped frames;
frame inspection and exported files matched the recordings. AV1's coded-width
difference was handled as padding. One recording expired during analysis while
its exported file remained available.

- [x] Optional frame/time/event labels and agent captions render in gutters;
  requested total dimensions and image crop rectangles remain accurate.
- [x] Delivered input timelines support event-selected sheets with timing offsets.
- [ ] Make the idle retention period configurable (the current default is
  thirty minutes for analysis workflows). Continue renewing it on inspection/status
  requests, retaining the existing recording-count and memory budgets, explicit
  release, and occupant-scoped authorization. Explicit exports remain user-owned.

## MCP

Configure an MCP client to launch:

```sh
weldctl --session weld-0 mcp
```

The generated tools include inventory `list`, `find`, `get`, `resolve`, `wait`;
input `input` (all keyboard and pointer actions, including cross-call holds);
viewport `resize`, `scale`; and `capture`, `capture_after`, `accessibility`, all prefixed `window_`.
Recording tools are listed in [Window recordings](#window-recordings), including
`record_input` with the identical action model. Redundant per-event MCP tools are
not published or callable. Existing CLI/JSON-RPC convenience commands remain thin
adapters to the shared native dispatcher and scheduler.
MCP `window_list` defaults to control-enabled windows, including waiting persistent
slots. Pass `{"all_windows":true}` for the whole inventory. CLI/RPC `list` retains
the full inventory; `find` provides explicit application and control filters.
For equivalent filtered CLI queries:

```sh
weldctl --session weld-0 window find --controlled true --json
weldctl --session weld-0 window find draftship --occupied true --controlled true --json
```

Administrative grant creation and permission changes are exposed through the local
CLI/RPC and desktop binding. MCP control tools require an existing grant handle.
`server-less` supplies their descriptions and dispatch; the official Rust MCP
SDK supplies initialization, protocol negotiation and stdio lifecycle.
Results include structured content. Capture additionally returns an MCP PNG image
content block, allowing vision-capable agents to inspect the window directly.
Tool failures carry readable errors.
The bridge allows eight concurrent calls and performs blocking local RPC on
worker threads. An interrupted call's local RPC may continue until its bounded
wait completes. The endpoint runs as the same OS user.

## Accessibility inspection

Weld enables the session's AT-SPI `IsEnabled` flag when attaching its desktop
control service. Applications with an enabled accessibility bridge can then
publish their trees. This leaves the screen-reader setting unchanged.

Enable View access on a window, then use its copied control key:

```sh
weldctl --session weld-0 window accessibility --control w12 --max-nodes 64 --json
weldctl --session weld-0 window accessibility --control w12 --query save --role button --max-nodes 8 --json
weldctl --session weld-0 window accessibility --control w12 --max-depth 2 --json
```

The equivalent MCP tool is `window_accessibility`, with `control`, `query`,
`role`, `max_nodes` and `max_depth` arguments. Text search matches a substring
of the accessible name or application-supplied accessible ID; role matching is
exact. Both use lowercase comparison, and filters combine. Root depth is zero.
Results default to 256 nodes and depth 24, with maximums of 1024 and 24. Traversal
visits at most 1024 objects within a three-second request deadline and allows
two simultaneous inspections per host. Matching nodes carry role, name, states,
advertised actions and provider window-relative bounds. Bounds retain the
toolkit's coordinate units; check their relationship to the application's
viewport before using them as input coordinates.

`truncated` reports an incomplete traversal; `visited_nodes` distinguishes work
performed from matches returned. A node's `incomplete` flag marks unavailable
or shortened properties. IDs and parent IDs belong to one observation; filtered
results can omit a node's parent. These observations follow a changing UI and
should be refreshed before relying on old bounds. Actions are descriptive;
interaction continues through the existing pointer and keyboard operations.

The initial association requires exactly one managed native Wayland window for
the credentialed process and exactly one AT-SPI window owned by that same process.
Weld rechecks the association and original View grant before returning the tree.
Multiple windows report `ambiguous`; missing providers or unsupported native
credentials report `unavailable`. X11 association, cross-process embedded trees
and precise multi-window association require further identity support.

AccessKit-based applications must compile their Linux AT-SPI bridge. Draftship's
initial build with Blitz revision `d1b433edbc13da889228ae4f92908f7c28514019`
omitted `accesskit_unix` because `accesskit_xplat`'s default features were disabled.
Enabling `accesskit_unix` and its `async-io` backend exposed the tree successfully.
The provider currently supplies roles and text values, with mostly empty names,
missing bounds and no advertised actions;
see the pinned [workspace dependency](https://github.com/DioxusLabs/blitz/blob/d1b433edbc13da889228ae4f92908f7c28514019/Cargo.toml)
and [bridge features](https://github.com/DioxusLabs/blitz/blob/d1b433edbc13da889228ae4f92908f7c28514019/packages/accesskit_xplat/Cargo.toml).

## Remaining Draftship feedback

Whole-string UTF-8 typing is available for native Wayland windows. X11 text
delivery and explicit paste semantics remain follow-ups. Accessibility action
execution, bounded text/value inspection with sensitive-field handling, and
broader window association remain follow-ups. Mixed-version capability diagnostics
would make method/field mismatches during upgrades easier to identify.
Launch-bound window readiness, process filters, structured ownership refusals,
general ownership-change subscriptions remain
follow-ups. `request-control` already provides a bounded wait for local-to-remote
input handoff, with immediate completion when access becomes available.
The 2026-10-14 Draftship validation motivates these additions; the current frame
checkpoint supplies a bounded newer-frame observation for screenshot-based tests.

## Validation

```sh
cargo test --locked -p weldwm -p weld-control -p weld-remote-control -p weld-accessibility --lib
uv run check-control-launch --nested
uv run check-control-launch --nested --accessibility-app /path/to/zenity
uv run check-control-launch --nested --xwayland
uv run check-control-launch --nested --xwayland --text-app /path/to/zenity
uv run check-window-recording
cargo test --locked -p weldwm -p weld-recording --test recording
cargo test --locked -p weldwm -p weld-recording --test media -- --ignored
```

Validated against a real nested Foot window: CLI/direct RPC result agreement,
unknown methods, invalid parameter types, field-level schema export, MCP
initialization, tool listing, inspection, missing-window errors, a pending wait
completed by a second application launch, and orderly shutdown.
The same runner verifies real terminal input through MCP, pointer input,
unchanged desktop focus, independently sized 800×600 and 1600×1400 application
viewports, native-size clipped desktop peeks, MCP PNG content, revocation and
fresh grant identities. It saves window and desktop PNGs beside its logs.
The optional Zenity probe validates a real GTK accessibility tree through CLI,
RPC and MCP, name/role filtering, depth/result limits, View revocation and
control-only MCP listing with an explicit full-inventory override. Its tree is
saved as `accessibility.json`. The validated GTK entry dialog exposes 17 nodes,
including the entry field and both buttons, with window-relative bounds.
The XWayland-enabled run also validated the existing X11 launch probe; its
shutdown still reports the previously recorded stale Wayland socket file after
confirming the endpoint is no longer listening.

### Recording application audio

Set `include_audio: true` in `record` or `record_input` options to capture the
application's sound alongside its video. Audio defaults off. The recording info
includes `include_audio` and `audio_packet_count`; export mixes recorded streams
into one audio track. Sound may be shared with other windows of the same app.
See [Application audio](audio.md) for streaming support and routing limits.
