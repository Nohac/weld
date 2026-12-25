# weldwm tiling and workspaces

The graphical `weldwm` distribution combines `weld-tile` workspace management
with `weld-float` freeform interaction for selected windows. Headless session hosting rejects
`--config`, since it does not install a graphical window manager.

## Try it

```sh
cargo run -- --backend nested --config examples/master.sway.config -- foot
```

Alt+Enter opens additional terminals. Alt+Ctrl+J prepares a vertical split
around the focused tile; open another terminal to populate it. Alt+Ctrl+F does the
same horizontally. Alt+D/F/K/J focuses left/right/up/down, with arrow-key
alternatives. Shift moves the selected window through the split tree,
and Control adjusts width/height proportions. Alt+Shift+Q requests client close.
Alt+H invokes `weld hoist` through the existing hoist policy. Firefox is now
Alt+Shift+Enter, leaving Alt+F for focus-right. Ordinary clicks select tiles;
decoration close buttons work. Alt+Shift+Space toggles floating; Alt+Control+P
selects the most recently focused window in the other layout plane. Alt+left
drag moves floating windows, and Alt+right drag resizes from the pointer's quadrant.
Tiles resize at shared split boundaries, through a border drag or the same
modifier-right drag toward an interior edge.

Alt+P selects the parent split; repeated presses climb to the workspace root.
Alt+Control+Shift+P selects its remembered direct child. The selected group's
Weld borders use the focused palette while keyboard input stays with its
remembered client. Directional move, percentage resize, split preparation,
close and move-to-workspace commands target the selected group. Clicking a
window or switching window/workspace focus returns to leaf selection.
Splitting a selected group prepares a new enclosing split without changing the
group's internal layout; the next tiled window is admitted beside the group.
Moving the workspace-root selection transfers all its tiled contents as one
group. The source workspace keeps its identity/output, and floating windows stay
there. Both empty and populated destination workspaces accept the group.
Alt+Shift+P toggles stickiness: a floating window stays on its output when that
output changes workspace. A tiled window can retain the preference, but it
takes effect only while floating. Disabling stickiness leaves it in the current
workspace. Retained vacant/hoisted slots obey the same policy.

Alt+W selects tabbed layout, Alt+S selects stacking, and Alt+E restores the last
split layout (then alternates horizontal/vertical). These bindings also work
with the corresponding `$mod` commands in an explicitly supplied Sway config.

### Tabbed and stacked groups

`layout tabbed`, `layout stacking` (or `stacked`), `layout splith`, `layout splitv`
and `layout default` change the selected node's parent layout. Selecting the
workspace root targets its contents. This differs from `splith`/`splitv`, which
prepare a new split around the selected node for the next admission.
`layout toggle` cycles split → stacked → tabbed → remembered split;
`layout toggle all` includes both split orientations. Explicit lists such as
`layout toggle tabbed stacked splitv` are supported; unknown choices reject the
configuration candidate rather than being silently ignored.

Each overlapping group shows its last-selected child branch. Directional focus
uses left/right for tabs and up/down for stacks, with the existing wrapping and
ancestor traversal policy. Movement reorders children, enters groups, or extracts
at an edge using those same layout axes. Nested splits, group selection, close
recovery and workspace transfers retain their ordinary tree identities. Closing
to a single tab retains the layout for the next admission. Split proportions
survive layout changes; resize operations skip overlapping groups and resize a
matching split ancestor.

The group owns one rounded outer border and shadow around its headers and
content. All descendants join that frame: internal splits have no gaps, independent
borders or shadows, and only leaves touching its outer bottom corners round.
Shared split edges use a single divider with the configured tiled border width
and the ordinary content-border color policy. The divider occupies reserved
space rather than covering client pixels; no wallpaper gap is introduced.
Nested tab/stack groups keep their own headers and selection while sharing the
outermost frame. Moving a window or group out restores its standalone styling.
Group chrome follows the configured default tiled border and SSD palette;
client-drawn controls inside window geometry remain application content.
Headers show the current child title (or its remembered descendant's title),
and clicking one activates that branch's remembered window. Selecting a parent
highlights all descendant headers; returning to a leaf restores its individual
highlight in the same update. Fullscreen and
hidden workspaces suppress the group UI. Scrolling a header cycles that group's
active branch, wrapping at its ends and restoring the branch's remembered leaf.
Wheel fractions and touchpad motion accumulate into whole steps; leaving the
header or ending the gesture clears the partial step.

The `font` directive configures these titles, for example
`font pango:monospace 8` or `font pango:DejaVu Sans Bold Italic 14px`.
Pango parses the family, weight, slant and width. Plain sizes are points,
converted at 96 logical pixels per inch; a `px` suffix selects logical pixels
directly. Output scaling is then applied by the presenter. Header height adjusts
with the font size, and long titles stay on one clipped line. An empty client
title falls back to its app ID.

Font changes apply on configuration reload. Invalid sizes reject the candidate
and preserve the current configuration; sizes must be positive and at most 512
logical pixels. Removing the directive restores 14px system sans-serif.
weldwm warns and skips font directives requesting family fallback lists,
variants, rotation, font variations or OpenType feature settings.

Inactive tab/stack branches remain mapped and retain buffers and hoist slots.
Only local presentation demand pauses; independent active remote/capture claims
continue through the existing consumer policy. Layout geometry and header nodes
are retained across unchanged frames. Physical mixed-scale output validation
remains part of the manual checklist.

The example starts Waybar with `examples/waybar.jsonc` and `examples/waybar.css`;
launch from the repository root so those relative paths resolve. Waybar's
`ext/workspaces` module displays existing workspaces and switches them on click.
Alt+Space opens Rofi's application launcher (`drun`). Both programs must be
installed, with native Wayland support in Rofi.

Alt+1..9 and Alt+0 select workspaces 1..10. Add Shift to move the selected
window without following it. These are logical Alt bindings; the example's
keymap makes physical Windows produce that modifier.

Graphical weldwm selects configuration from `--config PATH`, then `WELD_CONFIG`,
then `$XDG_CONFIG_HOME/weld/config` (or `~/.config/weld/config`), then the
`weld/config` file in each absolute `$XDG_CONFIG_DIRS` entry (default `/etc/xdg`).
Finally it tries `examples/master.sway.config` in the working directory, so
`cargo run` from the repository root works without extra arguments. A missing
explicit file or an invalid selected file fails; discovery does not hide load
errors. A supplied file may be a Sway config; unsupported features are skipped
with source-located warnings. Headless session hosting needs no config.

Inside a graphical session, automatic backend selection uses a nested host.
Implicit nested sessions use `weld-nested-PID`, keeping their Wayland listener,
control endpoint and device state separate from the desktop's `weld-0`. The
startup log prints the session name. `--wayland-socket NAME` overrides it and
fails if occupied. Bare-TTY DRM selection and its `weld-0` default are unchanged.

Alt+Shift+R reloads the selected file. The file replaces, rather than overlays,
the configuration plugin's bindings; omitted settings return to their native
defaults. Parse/translation failure leaves the old bindings and settings active.
There is no file watcher yet; reload rereads the selected path without repeating discovery.

Check a file without opening a compositor, connecting a transport or running its
startup commands:

```sh
cargo run -- --validate-config --config ~/.config/sway/config
```

The check reports usable binding/startup-command counts and every skipped feature.
An `exec` command is preserved and resolved by the shell when launched. Use a
binding to Weld's supported `exit` command to end the session. Children launched
by Weld receive its private `SWAYSOCK` and `I3SOCK`. The endpoint supports binding
mode queries and subscriptions, including Waybar's `sway/mode` module.
Tree/output queries support Grimshot's selectors. Workspace buttons use
`ext-workspace-v1`; IPC command execution and the remaining Sway query families
remain follow-ups.

The [typed configuration pipeline](configuration.md) describes syntax generation,
native contract ownership, preparation, and validation.

## Supported configuration

DRM output scale accepts connector names, quoted EDID identifiers, or `*`:

```sway
output * scale 1
output "Example Panel SERIAL-7" scale 1.5
```

The identifier is the monitor's manufacturer, model and serial joined with spaces;
startup logs print it alongside the connector and selected scale. Missing fields
use `Unknown`. Outputs without readable EDID remain selectable by connector or `*`.
Named scale rules override wildcard defaults; the last matching named rule wins.
Line and block forms work at startup and on config reload. Removing a scale rule
restores the startup fallback (`--scale` for the primary output, otherwise 1).
Nested outputs retain the parent compositor's scale. Output positioning and
adaptive sync are reported as unsupported while scale on the same line applies.

- `set $name VALUE`, with ordered substitution in bindings, settings and commands.
  Values can refer to earlier definitions; redefinition affects later lines.
  Longer variable names match first. Expansion is single-pass, including inside
  quotes, and reparses the expanded spelling. Unknown shell variables such as
  `$HOME` remain for the shell; unresolved variables in required literal/chord
  values are errors. `$$` protects a dollar sign and backslash-escaped dollars
  remain escaped. Expanded text and the variable table are each limited to 8 MiB.
  The internal syntax parser remains unexpanded; typed parsing owns this pass. Prefix/redefinition behavior follows [Sway 1.12's variable replacement](https://github.com/swaywm/sway/blob/1.12/sway/config.c)
  and [set handler](https://github.com/swaywm/sway/blob/1.12/sway/commands/set.c).
- `gaps inner N` and `gaps outer N`, in logical pixels, integer 0..65535.
  Geometry clamps gaps to available space.
- `default_orientation horizontal|vertical`, for new workspace roots only.
  Split-edge highlighting appears only after an explicit split command, on the
  right for horizontal insertion or bottom for vertical insertion. It clears
  when the split gains another child; an ordinary layout direction is unmarked.
- `smart_gaps on|off` removes outer gaps around a sole outer tiled frame.
  A tabbed or stacked group counts as one frame, including its nested splits.
- `smart_borders on|off` hides that frame's border. Pixel frames become bare;
  normal frames retain their header. Floating windows keep their configured frame.
  Tab/stack groups retain headers and internal dividers while their outside
  border, shadow and rounded corners disappear.
  `no_gaps`, `inverse_outer` and runtime smart-setting commands remain unsupported.
- `focus_wrapping no|yes|force|workspace` (default `yes`). Ordinary wrapping
  first searches ancestor splits for a directional neighbor, then uses the
  innermost wrap candidate. `force` wraps at the first eligible split edge.
  Directional output traversal is a follow-up, so `workspace` currently behaves like `yes`.
- `focus_follows_mouse yes|no` focuses a visible window when mouse motion enters
  it, without raising floating windows. The Sway interpreter enables it by default.
  Held buttons and active move/resize sessions suppress hover focus. Keyboard
  selection and layout changes beneath a stationary pointer retain focus until
  the pointer crosses into another window. `always` remains unsupported.
- `floating_modifier MODIFIER[+MODIFIER...]` configures shared window pointer chords:
  move for floating windows and resize for floating or tiled windows.
  An optional trailing `normal` is accepted; `inverse` remains unsupported.
  Reload replaces these bindings while retaining already captured releases.
  Omission disables modifier pointer chords; titlebar and resize handles remain usable.
- `floating enable|disable|toggle` and `focus tiling|floating|mode_toggle` are
  bound commands. Explicit plane selection restores that plane's most recent
  window in the active workspace; an empty plane leaves focus unchanged.
- `default_border normal|pixel [N]`, `default_floating_border normal|pixel [N]`
  and `none`, with widths 0..64 logical pixels. `new_window` and `new_float`
  are aliases. `normal` has a titlebar; `pixel` retains only the border; `none`
  removes chrome, shadow and resize hit areas. Modifier-based floating controls
  remain available. An omitted width uses 3 pixels.
- `corner_radius N`, 0..64 logical pixels, applies to decorated frames.
- `client.focused`, `client.unfocused`, `client.focused_inactive`,
  `client.urgent`, `client.placeholder`, `client.persistent_focused` and
  `client.persistent_unfocused` accept three to five `#RRGGBB`/`#RRGGBBAA` colors: border,
  background, text, indicator and child border. Omitted indicator/child-border
  colors use the border and background colors respectively. Normal frames use the first
  color on the upper border and child-border color elsewhere; pixel frames
  use child-border color throughout. Titlebar fill and controls use background
  and text. The focused tile uses indicator color on its right edge for side-by-side
  layout, or bottom edge for stacked layout, marking where the next window opens.
  The hint follows the current parent split and
  adds no chrome when smart borders, fullscreen or an
  explicit borderless style hides that edge. An active move/resize uses indicator
  color on all edges. The inactive palette
  currently identifies the parent of the focused dialog. Relocated windows
  retain their distinct configured red accent. Live attention requests use the
  urgent palette, including inactive tabs and their ancestor group frames.
- `border normal|pixel [N]|none|toggle` changes the selected window's frame.
  Per-window overrides survive global reload; live defaults apply to other windows.
- `bindsym CHORD COMMAND` and `bindcode CHORD COMMAND`, including inside modes.
  Modifiers are Mod4/Super, Mod1/Alt, Control/Ctrl and Shift. Named triggers include
  lowercase ASCII letters, digits, arrows, F1-F24, Return, Escape, Tab, Pause,
  Print, space, BackSpace, Insert, Delete, Home, End, Prior/Page_Up, Next/Page_Down,
  Caps_Lock, Num_Lock, Scroll_Lock, punctuation names and keypad names (`KP_0` through
  `KP_9`, `KP_Enter`, `KP_Add`, `KP_Subtract`, `KP_Multiply`, `KP_Divide`, `KP_Decimal`).
  The generated key vocabulary in `tools/config-codegen/sway.json` is exhaustive.
  Named triggers retain physical-position semantics; modifiers follow Weld's
  configured XKB map. Full symbolic `bindsym` matching remains a follow-up.
  `bindcode` uses XKB codes: Linux evdev code plus eight (e.g. 36 is Return).
  Numeric and named bindings normalize to the same identity for duplicate checks.
  Codes must be integers in 9..4294967294 (excluding the reserved invalid XKB
  code); modifier-only
  `bindcode` chords and multi-key combinations are not supported.
- `input type:keyboard { ... }` or `input * { ... }`, and their single-line
  forms, with `xkb_rules`, `xkb_model`, `xkb_layout`, `xkb_variant`, `xkb_options`.
  Values are literal XKB names, optionally quoted; empty quoted options clear
  configured swaps. Per-device keyboard selectors remain a follow-up.
  Directives apply in source order to the single native seat.
- `input type:touchpad { ... }` and single-line forms support `tap enabled|disabled`,
  `tap_button_map lrm|lmr`, and `click_method none|button_areas|clickfinger`.
  Wildcard `*` and exact `vendor:product:name` selectors also work for these
  preferences. Exact identifiers override type rules, which override wildcard
  rules; later declarations at the same specificity override individual fields.
- `seat * xcursor_theme THEME [SIZE]`, also accepted inside a `seat *` block,
  updates cursor artwork and logical size. Omitting size uses the startup size;
  removing the directive restores the startup theme and size. Named seats remain
  a follow-up. See [cursor configuration and runtime exposure](xwayland.md#cursor-configuration-and-application-runtimes).
- `workspace NAME output CONNECTOR [FALLBACK...]`. The first available connector
  wins; `primary` and `nonprimary` are supported selectors. An exact name rule
  takes precedence over a digits-only number rule. The first directive for an
  exact workspace name wins. Missing connectors fall back to the current output.
- `workspace NAME`, `workspace number NAME`, `workspace next|prev`,
  `workspace next_on_output|prev_on_output`, `workspace back_and_forth|current`.
  The `number` form finds a leading number even in a name such as `3: work`.
  Quoted reserved words remain literal names. Names can contain spaces; escapes,
  unresolved variables and command sequences are rejected in this subset.
- `move [container|window] to workspace TARGET` and `move workspace TARGET` use
  the same targets and move an individual selected window without following it.
- `exec [--no-startup-id] COMMAND` starts a command once after initial configuration.
  `exec_always` also starts it after each successful reload. Commands keep their
  source order and use the host-owned client launcher, with Weld's Wayland socket
  and toolkit environment. Failed configuration reloads launch nothing.
  `--no-startup-id` is accepted; activation tokens are not currently issued.
- `bar { swaybar_command COMMAND }` starts an explicitly supplied bar command
  once, using the same startup queue as `exec`. Other bar fields warn and skip;
  the bar application owns its configuration. No default `swaybar` is started.
- Bound commands: `splith`, `splitv`, `split h|v|horizontal|vertical`,
  `focus left|right|up|down`, `move left|right|up|down`,
  `resize grow|shrink width|height N px|ppt [or M px|ppt]`, `mode NAME`,
  `kill`, `reload`, `exit`, and `exec COMMAND`.
  When both resize units are supplied, tiled layouts use the percentage amount
  and floating windows use logical pixels. Floating resizes preserve the window's
  center and respect client size limits.
  Exec runs the preserved shell command through `sh -c` when invoked, never
  during parsing. A whole-command pair of outer quotes is removed when it is
  the sole argument; quotes within a multi-argument command are retained for
  the shell. Bound `exec_always` behaves like bound `exec`.
  Bindings fire once per fresh press, not
  repeatedly while held.
- `mode [--pango_markup] NAME { bindsym ... }` defines a binding context;
  `bindcode` is also accepted inside it.
  `mode NAME` switches context before the next raw input event. Successful reload
  keeps the current mode when it remains defined, otherwise selects `default`;
  releases of consumed shortcut keys remain consumed across the transition.
  Waybar receives the current mode on subscription and subsequent mode changes.
  From a terminal launched inside Weld, `swaymsg -t get_binding_state` queries
  the active name and `swaymsg -t get_binding_modes` lists configured modes.
- Weld-specific commands use the existing command grammar: `weld hoist`,
  `weld output-debug`, and `weld scale increase|decrease|physical`. Scale bindings
  are registered only on DRM. `weld persistent enable|disable|toggle [identifier]`
  controls [persistent windows](#persistent-windows).

- `for_window [CRITERIA] COMMAND[, COMMAND...]` applies ordered commands to the
  matching window. Supported actions are `weld persistent enable [identifier]`,
  `weld persistent disable`, `border normal|pixel [N]|none`,
  `floating enable|disable`, `move [container|window] to workspace [number] NAME`,
  `move workspace [number] NAME`, `move absolute position X Y`,
  `fullscreen [enable|disable|toggle]`, and `sticky enable|disable|toggle`.
  Fullscreen and sticky actions explicitly target the matched window. Fullscreen
  takes effect at the next fullscreen presentation boundary; sticky behavior
  remains limited to floating windows on their current output. Toggle actions
  execute again on successful reload, just like other repeated rule commands.
  Absolute positions use logical output-layout coordinates and apply to floating
  windows. `move absolute position X Y` also works as a bound command, using
  the focused window and the same positioning implementation; tiled windows are
  unaffected. Quoted commas stay inside their argument. An unsupported action skips
  its entire rule under the warning policy.
  Criteria support `all` and regex matches for `app_id`, `class`,
  `instance`, and `title`, combined with AND. Missing native/X11 properties match
  as empty strings, following [Sway's criteria matching](https://github.com/swaywm/sway/blob/1.12/sway/criteria.c).
  Thus `[class="^.*"]` also matches native Wayland windows. Rules run in source
  order, once per matching occupant, including when a later title first matches.
  Later title changes preserve manual placement and border changes. Successful reload retries
  the new rules against existing windows; removing a rule leaves its previously
  applied state intact. Matching uses Rust `regex`; PCRE-only constructs
  such as look-around/backreferences and dynamic `__focused__` matching are not
  supported. X11 class remains the neutral application label for hoisting, while
  criteria distinguish class/instance from native Wayland `app_id`.
- `assign [CRITERIA] [→] [workspace] [number] NAME` chooses the first matching
  assignment during initial admission. Numbered targets reuse an existing
  numbered workspace such as `3:tools`. Later title changes and reloads leave
  already-admitted windows in place; use `for_window ... move ...` for a
  once-per-match move.
- `no_focus [CRITERIA]` suppresses automatic activation of a newly admitted
  window. The first window on an empty active workspace still receives focus;
  explicit navigation and pointer activation remain available.
  Initial plane/workspace preferences are applied before manager admission,
  and explicit-window actions preserve focus when moving a background window.

The rule slice has parser and policy integration coverage for command lists,
initial placement, batched admission, focus, late titles, assignment precedence,
and reload. Manual validation used Foot's app-ID override with the user's
existing floating/workspace rule.

Includes, general criteria commands, binding command sequences, semicolon-separated
rule commands, output assignments, and other blocks remain follow-ups.
`include` remains an error to avoid silently dropping a file's essential bindings.
Unknown input devices, unsupported keys, SwayFX effects and other window-rule actions warn and
skip. Volume, mute, play/pause, next and previous media-key names are supported,
along with `XF86MonBrightnessDown`, `XF86MonBrightnessUp` and `XF86AudioPause`.
The pure parser preserves more syntax than
the distribution currently interprets. weldwm configuration owns launcher, exit,
output diagnostics and hoist bindings as well as tiling bindings. Reusable
plugins expose typed actions without installing those default keys. A supplied
empty config therefore installs no weldwm bindings. Reserved DRM Ctrl+Alt+Fn
console switching remains a separate backend escape mechanism.

## Keyboard mapping

The example config swaps Caps/Ctrl and left Alt/Windows, and binds weldwm
commands to logical Alt (Mod1). With those swaps, use the physical Windows key
for the shortcuts above; logical Super remains available to the parent
compositor. Change Mod1 to Mod4 in the config to choose logical Super instead.
These are explicit file settings in both nested and DRM modes.
The native fallback is US with no XKB options; `XKB_DEFAULT_*` environment
variables no longer supply keyboard configuration. Put those preferences here.

```sway
input type:keyboard {
    xkb_layout us
    xkb_options ctrl:swapcaps,altwin:swap_lalt_lwin
}
```

Weld resolves physical input using its own keymap before matching shortcuts,
then forwards unchanged physical keycodes to applications with that same
compiled keymap. The parent compositor can still consume shortcuts before Weld
receives them. Hold modifiers after entering the nested window; inheriting keys
already held on host focus entry is not implemented.

Keymap compilation happens before a candidate config is installed. Native
publication occurs between input batches and waits for local and client-visible
held keys to be released. A changed map starts with fresh lock/layout state;
reloading an identical map leaves that state intact. Legacy repeat settings
retain their existing ownership and are independent of XKB options.

## Pointer devices and cursor reload

The DRM backend applies typed pointer preferences between native input batches
and reapplies them when devices are added. Removing a preference restores the
device's libinput default. Unsupported hardware settings produce a warning.
Nested sessions leave physical-device configuration with their parent compositor.

```sway
input type:touchpad {
    tap enabled
    tap_button_map lrm
    click_method clickfinger
}
seat * xcursor_theme "Bibata-Modern-Amber" 30
```

Input and seat directives accept trailing comments. Invalid values for supported
settings reject the candidate reload atomically, preserving current preferences.
Cursor configuration is applied before new apps launch, including during reload.
Named cursors use the configured artwork; X11 applications receive XSettings,
X resources and launch-environment defaults. Managed theme links expose artwork
through the user icon directory and are removed when the last Weld session
releases that theme. See [XWayland](xwayland.md) for sandbox visibility and cache
limitations.

## Ownership and live behavior

### Workspaces

`weld-window::workspace` owns session-stable workspace IDs, names, selection
history and local visibility. `WorkspaceMember`/`WorkspaceWindows` and
`WorkspaceOutput`/`OutputWorkspaces` are Bevy relationships with maintained
inverse collections. Removing an output clears its association without
destroying workspaces or managed windows. A `TileWorkspace` marker attaches a
tiling tree to that shared workspace entity; the tree has no global root.

The i3 plugin creates one visible workspace on each output. Initial names come
from assignments to that output, then switch bindings in file order, then the
first unused positive number. Existing workspaces stay on their assigned
outputs. Selecting one on another monitor changes management focus there;
the old monitor keeps its visible workspace. Creating an unassigned workspace
uses the currently focused workspace's output.

Switching preserves each tree, proportions and branch history. Moving a window
updates its layout edges, workspace relationship, output and visibility before
the next action. The source restores branch-local selection; the destination
remembers the arriving window. Hidden empty workspaces are retired and explicit
back-and-forth can recreate them by name. Retained vacancies and hoist slots
count as members and prevent retirement.

Visibility changes hide local window and popup presentations while retaining
client occupancy and hoist overrides. The window domain publishes frame demand
after final management reconciliation: hidden windows, fullscreen-occluded
windows, windows without an output, and detached hoist sources pause their local
frame opportunities. Managed popups inherit their root's demand; desktop-layer
popups keep their separate presentation policy. Only changed demand is sent.
Showing a window restores pending callbacks and explicitly wakes native
presentation, so resuming requires no new client commit. An active remote
consumer keeps its source running even on a hidden source workspace. Hiding a
remote receiver pauses that receiver's claim instead; other active consumers
continue. Mapping, occupancy, output membership and GPU lease lifetime remain
intact. Capture integration can use independent active claims, but an OBS/capture
consumer is not added by this slice. Callback throttling is cooperative: apps
which draw without waiting for callbacks can still consume resources.
Output loss reassigns surviving workspaces to an available output. With no
outputs, windows remain hidden and retain their layout until one returns.
Production DRM connector hotplug itself remains outside this slice.

Reload publishes new creation/assignment preferences without moving existing
workspaces or rewriting their layouts. Use a fresh workspace or restart the
test to exercise a changed assignment. weldwm publishes workspace names, active
states and output membership through `ext-workspace-v1`, including click-to-switch
activation. See [desktop layer surfaces](layer-shell.md#workspace-controls).
Workspace-list IPC, pointer warping, blank-output pointer focus, `focus output`,
`move workspace to output` remain follow-ups.

`workspace_auto_back_and_forth yes|no` defaults to `no`. When enabled, a named or
numbered switch to the selected workspace returns to the previous workspace;
moving to that same target instead moves the selection to the previous workspace
without following it. `workspace --no-auto-back-and-forth NAME` and
`move --no-auto-back-and-forth container to workspace NAME` override the setting
for one command. `number NAME` works in both forms. Explicit `back_and_forth`
continues to work independently, including recreating an empty previous workspace.
Waybar activation and assignment rules select their exact target.

`rename workspace [OLD_NAME] to NEW_NAME` renames an existing workspace. Omitting
the old name uses the selected workspace. Quote multiword names. Identity, layout,
output, selection and membership survive; Waybar's workspace inventory and the IPC
tree publish the new name. Renaming an inactive previous workspace updates
back-and-forth history. A name already used by another workspace is rejected.

Example:

```sway
workspace 1 output eDP-1
workspace "2: recording" output DP-1 HDMI-A-1
bindsym Mod1+2 workspace number 2
bindsym Mod1+Shift+2 move container to workspace number 2
```

These output selection rules belong to `weld-i3-quirks`. The shared primitives
allow presentation policies to choose different workspace/output arrangements.

### Tiling and configuration

`weld-window` still owns managed-window identity, occupancy, focus effects and
client resize requests. `weld-tile` owns an ECS tree of ordered split containers
and managed-window leaves. Public queries expose container IDs, axes, weighted
children and parent edges. Entity references are process-local; stable window
and container IDs are separate. Persistence storage is not implemented.

The Sway backend's optional input module translates keyboard, pointer-device,
cursor directives and binding chords into `weld-input` types. Winnow captures chord tokens and quoted
values; the translation layer validates modifier names and aliases. weldwm
selects the file and installs typed settings. `weld-i3-quirks` consumes the Sway
parser/input output and translates supported settings and actions. It owns
i3 directional navigation, structural movement and close-focus restoration over
the shared tree.
weldwm supplies the interpreter's typed command extension for the `weld`
vocabulary and executes shell/distribution effects.
Applying a valid candidate
replaces its owner-scoped keyboard bindings and settings through a typed
`SystemParam` borrowing just those resources. Old queued binding IDs cannot invoke new bindings, and consumed
key releases remain consumed across replacement.

Gaps relayout existing windows. Default orientation does not rewrite existing
containers. Commands execute in order, resolving focused-target commands at
execution time. weldwm queues typed shortcut events; each observer's deferred
effects finish before the next shortcut is resolved. Focus and move actions trigger
`I3FocusRequest` and `I3MoveRequest`; other tiling actions trigger `TileRequest`, so focus followed by
hoist selects the updated target, while a
reload invalidates remaining old binding IDs in the same batch.

`TileSystems` orders focus recovery, workspace preparation, buffered commands, distribution
actions and final layout within window management. Admission and output changes
remain tiler-owned. Systems and observers declare their component/resource access
with queries and typed parameters; deferred spawns and reparents are published
before dependent layout or actions. Layout skips unchanged frames, traverses
borrowed child lists and writes geometry only when it differs. Membership changes
trigger pruning; retained client-buffer updates leave the tree untouched. The operation
queue is bounded to 256 and split depth to 64. Animation is not part of layout.
Native and i3 focus requests waiting for the first workspace share that queue,
so startup buffering preserves their relative arrival order.

Retained vacancies occupy real slots without fake client surfaces. The hoist
adapter can detach/reclaim occupancy and override presentation without changing
the leaf identity or slot. Ordinary window removal prunes the tree; explicit
single-child splits remain available for the next admission. weldwm directional
moves reorder adjacent leaves, enter neighboring branches, or extract the selected
window into an ancestor. Branch entry uses the near edge on a matching axis and
the remembered child on a perpendicular axis, recursively. A perpendicular move
at workspace level groups the remaining contents under their original axis and
reorients the outer workspace. Moving out preserves explicit one-child splits;
empty source groups are removed, and redundant alternating wrappers are flattened.
Movement retains selection and does not wrap at a workspace edge.
A singleton inside a direct workspace child also stays in its group at that
edge when there is no adjacent output to move onto.
Resizing transfers a share within the nearest matching-axis ancestor's adjacent
sibling pair, bounded to 5..95 percent of that pair; this is native policy, not
an exact Sway resize compatibility claim.

Directional focus in weldwm follows split ancestry rather than window-center
distance. Entering a sibling branch restores its most recently focused window;
closing the selected window first looks within its former branch, then climbs
outward. All accepted window focus changes contribute to shared tree-node history, including
clicks and new-window admission. Collapsed branches pass their focus-order position
to their surviving child. Retained slots participate even without an
occupant. Other users of `weld-tile` retain its default geometric navigation and
fallback policy unless they install and use the i3 actions.

The first adapted i3 scenarios and deferred test families are recorded in
[`weld-i3-quirks/UPSTREAM.md`](../crates/weld-i3-quirks/UPSTREAM.md).
Floating an entire selected group and group fullscreen remain
follow-ups; floating/fullscreen commands currently target the keyboard-focused
window. Directional cross-output movement remains a follow-up. Native
`TileOperation::Move` remains the geometric
leaf swap as a native primitive; weldwm's Sway `move` bindings use the i3
policy instead. Resized shares follow same-parent reordering, cross-parent arrivals
receive the mean existing share, and flattening preserves internal proportions.

## Persistent windows

```sway
bindsym $mod+Shift+i weld persistent toggle
for_window [app_id="^game-preview$"] weld persistent enable
client.persistent_focused   #2dd4bf #134e4a #f0fdfa #ccfbf1 #2dd4bf
client.persistent_unfocused #0f766e #132b29 #99f6e4 #5eead4 #0f766e
```

Enabling captures the current occupant's identity. The optional selector is
`auto` (default), `app_id`, `class`, `instance`, or `title`. Automatic capture
prefers native app ID or X11 class plus instance, then falls back to title.
Replacement uses exact captured values; `for_window` keeps its usual regex
criteria for deciding which apps initially become persistent. Repeated enable
preserves the original capture across title changes and config reloads.

Closing the app keeps its window ID, workspace, tile position or floating
geometry. A replacement from the same source, with the same toplevel kind and
parented status, occupies the oldest available matching slot. Occupied,
presentation-overridden and admission-held candidates remain unavailable.
Closing an empty persistent slot removes it. Disabling persistence restores
ordinary vacancy cleanup. A hoisted persistent app that closes returns its
source slot to the matching placeholder.

Empty slots show a solid `client.placeholder` background, the captured match
and a close hint. Placeholder text uses the configured font with an 18-logical-
pixel minimum. Interactive toggles show a centered, input-transparent notice
with the state and match for 1.5 seconds; its corners follow `corner_radius`.
Config enable/disable rules apply quietly. Persistent palettes cover leaf
frames, group headers and the active group's frame. Smart borders, gaps and
solo-window corner suppression continue to apply.

Retention lasts for the running Weld session. Config rules reapply at startup;
saved layout restoration across Weld restarts is a future slice.

## Deliberate boundaries

Resize-increment/aspect hints, restart layout restoration and broader Sway
IPC remain follow-up slices. Popups keep the existing presentation path rather
than becoming tiling leaves. Declared transient toplevels float and center over
their parent's geometry. Unparented dialog, splash, utility and toolbar windows,
and windows fixed on either axis, float and center in the active workspace's
output work area. These decisions use protocol hints, never application names.
Popups retain their own
protocol positioning and never become floating managed windows.

### Mixed floating and tiled windows

The workspace retains `ManagedBy`, membership, visibility and output ownership
for both modes. `FloatingWindow` selects the freeform plane. Switching to floating
removes the leaf from layout and retires empty split containers; switching back
restores its former slot when that parent still exists, otherwise appends to the
workspace root. The last freeform geometry survives a tiled interval. Occupancy,
window identity and hoist state are preserved.

`FloatBehaviorPlugin` supplies movement, resizing and stacking for those marked
windows. `FloatPlugin` remains the separate floating-first admission assembly.
Workspaces remember floating selection and support moving floating windows to
another workspace without adding a tile. Native Wayland and X11 size hints and
X11 window types travel with the toplevel role, including through hoisting.
Floating geometry and configure requests respect minimum/maximum client sizes;
tiled and fullscreen configures use the assigned area. Wayland clients receive
tiled-edge state, and X11 clients receive the maximized state used for tiling.
The layout mode travels atomically with size/resizing/fullscreen, including on
remote reclaim. Rebuild both hoist peers after this wire-shape change.
Cross-output workspace transfers preserve output-local freeform geometry;
clamping a large floating window onto a smaller destination remains a follow-up.

### Mouse resizing

`WindowPointerPlugin` owns picking, modifier chords, native-grab requests,
frame-paced motion and matching-button release. Configuration publishes
`WindowPointerSettings`; float and tile policies accept supported interactions.
Acceptance installs the session, input owner and policy anchor atomically.

The tiler resolves each requested edge to a neighboring pair of split branches,
walking ancestors when necessary. Corner drags can adjust different ancestors
on the two axes. Motion changes only the pair's weights, preserving their total
share and a five-percent minimum per branch. Outer output edges without an
adjacent branch are no-ops. Tree changes, hidden workspaces and fullscreen retire
the active resize; a release of another mouse button leaves it active.

### Decorations

weldwm publishes `SsdSettings` alongside the other typed settings. Geometry
changes replace affected SSD projections before presentation metrics are
reconciled, preserving floating client-content size and allowing tiled layout
to keep its outer rectangle. Color changes update existing roots. Popup mounts
follow the replacement root through the shared window presentation contract.
An explicit per-window border rule or border command requests compositor-owned
presentation even when the client declares its own decorations. The same frame
decision is used by both presentation paths. Existing controls drawn inside the
application's content remain intact. Global default styles select metrics for
Weld frames, including frames around opaque remote content.
Mode classification happens before presentation claim so a newly admitted dialog
gets its floating frame metrics before centering. Per-window style belongs to
the durable window and intentionally survives vacancy and occupant replacement.

The example uses pixel borders for tiles and normal frames for floating windows.
Alt+B cycles the selected frame; Blender launch moved to Alt+Shift+B.
It enables smart gaps/borders, so a sole tile has no pixel frame or outer spacing.
The tiler publishes `WindowInSoloFrame` for every leaf in the workspace's sole
outer frame. A tab/stack group shares this fact across all its descendants;
adding a separate neighboring tile restores the configured outer spacing and
chrome. Floating windows are excluded and retained hoist placeholders keep their
tree slots. Initial admission publishes group geometry and styling before
presentation claims, so new windows join their group on the first rendered frame.
Settings and the per-window requested border style survive cardinality changes.
Border toggles operate on that requested style, including while fullscreen;
automatic hiding changes presentation without replacing the preference.

The basic on/off policy follows the [Sway command documentation](https://github.com/swaywm/sway/blob/master/sway/sway.5.scd).
Normal titlebar retention follows [Sway's view geometry](https://github.com/swaywm/sway/blob/master/sway/tree/view.c).

## Fullscreen presentation

`fullscreen enable|disable|toggle` translates to the native `FullscreenPlugin`.
The example uses Mod+A; it also exits exclusive fullscreen. Mod+Shift+A invokes
the Weld extension `weld fullscreen exclusive`, toggling the exclusive variant.

Both variants retain workspace/tree membership, suppress unrelated windows,
remove Weld chrome, and configure the client to the output logical size. Normal
fullscreen keeps overlay launchers available. Exclusive fullscreen suppresses
ordinary layer-shell presentation and keyboard routes, including overlays;
compositor shortcuts remain active. Related declared dialogs and popups remain
usable. The ordinary frame, freeform geometry and stacking return on exit; tiles
use the current layout if output size or other windows changed in the meantime.
Switching workspaces suspends the output claim until the workspace returns.
Exit fullscreen before changing between floating and tiled layout.

Wayland and X11 client requests share this policy. Requests survive admission;
a visible background client cannot steal fullscreen focus. Configure size,
resizing and fullscreen state travel together through the shared adapter and
hoist transport. Rebuild both peers after this wire-shape change. The XR shell
continues to own spatial window sizing and ignores desktop fullscreen intent.

For mapped XDG windows, the configure carrying the new state and size answers
the fullscreen request. Sending the previous state first can cancel a browser's
video fullscreen transition. Weld acknowledges an already matching state
immediately. If the presenter sends no configure, Weld replies with the current
state after one second so a client can finish a declined request.

Exclusive fullscreen here is presentation/input policy. Direct scanout and
suspending unrelated encoded streams are separate work. Physical multi-output
and DRM validation remain on the daily-driver checklist.

## Attention

Application attention arrives through the shared toplevel hints, including from
hoisted clients. Rebuild hoist peers together after the addition of the urgency
field. Window inspection and the Sway IPC tree expose `urgent`; ancestors aggregate
their children's attention. Urgency changes selection styling without changing
desktop selection or input ownership.

## Next improvements

- **Focused pane within a shared frame.** The current nested tab/stack styling
  is visually accepted, but the group-wide border can make the focused inner
  window ambiguous. Explore highlighting the perimeter and divider segments
  adjoining that window, while preserving the single outer frame and gapless
  interior. Distinguish leaf focus from parent/group selection and inactive tabs.
  This is deferred; the segment treatment remains a design option.
- **Host keymap inheritance.** Explicit Weld keyboard configuration works in
  nested and DRM hosts. Automatically inheriting a parent compositor's keymap
  remains a separate option; Winit currently hides that protocol information.
- **Directional native splits.** Express native split requests as Left, Right,
  Up and Down, including which side receives the next window. Map Sway/i3's
  horizontal/vertical commands through the compatibility adapter. Define native
  settings and operations around that directional capability; an internal axis
  may still serve the geometry calculation.

These are follow-up changes to the current implementation. Existing comment
wording will be improved when the relevant code is revisited, following the
contributor guidance on concrete, positive descriptions.

Automated checks cover split geometry, removal, vacant slots, occupancy
detach/reclaim, shared decoration-aware resize effects, live settings,
directional operations, batched navigation, config rejection, and shortcut
replacement/release behavior. Workspace integration tests use synthetic outputs
and adapted i3 scenarios; they do not establish physical multi-monitor validation
or complete Sway compatibility.

The initial nested smoke run completed with three real `foot` windows tiled
across the output and a captured screenshot. It also emitted Vulkan acquisition
fence-validation errors; this slice does not claim a warning-free graphics path.
