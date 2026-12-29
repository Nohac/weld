# Architecture

This document records the repository's implemented ownership and lifecycle
boundaries. The subject-oriented [Weld specifications](spec/README.md) preserve
project intent and future direction without presenting it as current behavior.

Weld is a workspace of reusable layers and one standard distribution.
The root manifest owns dependency paths, build profiles and patches;
`apps/weldwm` owns the standard application and its tests/benchmarks. It is the
workspace's default member, preserving plain `cargo run` from the root.
Consumer-specific dependency features remain in each package manifest.

The runtime responsibilities are:

- `weld-audio` owns native PipeWire routing, discovery, shared application capture
  subscriptions, and receiver playback on independent worker loops. Launch owners
  retain private outputs; hoist mappings and recording grants retain consumers.
  Native launching bridges the Wayland listener identity into inherited audio
  properties. Discovery prefers that identity and uses exact PID matches only
  for unattributed windows, without inspecting process ancestry.
  `weld-media` supplies bounded timestamped PCM contracts. Iroh carries audio in
  independent datagrams; recording storage spools packets and export mixes them
  into a stereo track. See [Application audio](audio.md) for routing, limits,
  platform support, timing, and validation.

- `weld-system` owns process-wide descriptor admission shared by native launch,
  audio workers, recording, and Vulkan setup. Reservations account for concurrent
  construction and preserve host-servicing headroom under the current soft limit.
  It also supplies Unix descriptor packet handling for local hoists and private
  media children.

- Attributed launches split native process/socket ownership from admission policy.
  `weld-core` accepts launch listeners into the existing Smithay display and stamps
  host-local metadata before surface admission. The distribution resolves launch
  intent through a bounded policy channel before spawning, retains workspace and
  owner metadata, and grants control through the existing remote-control owner.
  A native launch owner releases its socket and private audio after the original
  child, attributed connections, and inherited-identity descendants finish.
  Retirement wakes policy to discard the admission record. Process inspection
  runs on a background worker and conservatively retains inconclusive contexts.
  `WindowManagementHold` keeps headless applications outside local managers;
  peek admits them without transferring viewport ownership. `WindowDismissOnClose`
  routes local close to a dismissal event, preserving the application. See
  [Native application launch](native-launch.md) for lifecycle and commands.

- `weld-remote-control` owns bounded local window-control operations, occupant-scoped
  handles and native adapter servicing. It reuses the hoist source relay's input
  seat and retirement ledger. Composed view geometry and hit testing live in
  `weld-hoist-core` for both encoded presentation and remote-control capture.
  The distribution attaches in-memory grants to managed windows and exposes
  operations through `weld-control`. Persistent slots retain an authorized
  permission policy independently of occupant-scoped grants. Random eight-character control IDs identify
  application incarnations, while slot shorthands resolve once to the current grant.
  Bounded input checkpoints record the retained composition revision when native
  effects leave the relay queue. Capture waits require a newer composition revision
  and retain the resolved grant through asynchronous readback. `WindowExternalControl`
  retains independent viewport sizing; `WindowLocalInputBlocked` controls local
  keyboard focus separately. Local takeover pauses remote mutations using an
  ownership epoch and waits for native held-input retirement before enabling
  local input. Modifier-only shortcut state lives in `weld-input`; native keyboard
  delivery masks the consumed modifiers while shell matching keeps physical state.
  Returning to remote input retires surface-scoped local sequences in
  `ClientRuntime` before publishing new focus and pointer routes. Native cleanup
  targets local seats; late physical releases are consumed by the shared runtime.
  Whole-text operations use a bounded `weld-client::TextInput` keyboard event.
  Native Wayland delivery translates it into Smithay's temporary keysym batches,
  preserving clipboard selections and the seat's physical keymap state.
  `weld-remote-control` validates keyboard sequences, resolves named keys through
  source-scoped native queries, and schedules paced text, grouped key transitions
  and waits with adapter deadlines. Compact positional action rows decode into
  typed plans; whole-plan validation checks key balance and the timing budget.
  Interrupted held-key sequences reuse the relay's native input retirement.
  Every step retains the initial grant and ownership epoch; receipts track
  completed progress across interruption. CLI/RPC/MCP share the action union,
  with Schemars supplying its positional action schema. Named pointer buttons,
  repeated clicks, wheel notches and pixel gestures share native pointer validation
  and delivery; standalone repetitions reuse the sequence scheduler. MCP exposes
  `input` and `record_input` as its input API; CLI/JSON-RPC keep convenience commands.
  Both paths carry one `InputSequenceOptions` contract. Explicit `keep_pressed`
  retains keys/buttons across calls, with per-window held-state validation and
  the existing relay cleanup on interruption, takeover or retirement. Motion easing
  applies to elapsed-time progress on that same scheduler. Public control responses
  use a JSON serialization adapter that omits null object fields while preserving
  positional arrays and protocol envelopes; native binary serialization is unchanged.
  On-demand native GPU snapshots reuse source composition and asynchronous
  readback, retaining input leases until sampling completes. See
  [Native window control](native-window-control.md).
  Local handoff requests pass through the bounded control administration channel.
  The distribution owns an occupant-scoped pending response and completes it when
  local input is released. RPC timeout cancels the request and wakes policy cleanup;
  dropping a pending window request completes its waiter. The UI consumes a
  `ControlRequested` marker for the Interact-button attention state.
- `weld-recording` owns bounded encoded clips and frame/contact-sheet/video
  inspection. Its in-process sink consumes the existing `EncodedSourcePort`,
  retaining packet boundaries and original observation timestamps. Cropped
  composed views enter the ordinary streaming encoder backend. A bounded worker
  spools packets into anonymous temporary files, with transport backpressure and
  completion notifications. Live timeline snapshots are copied only on request.
  Controller cursor overlays are opt-in and retained as owned composition data;
  snapshot and encoder GPU composition share the cursor raster/hotspot policy.
  Cursor-only changes can generate recording frames without changing client revisions.
  The recorder retains bounded input-row acknowledgements on its clock for event
  selection. Optional sheet labels/captions reserve gutters outside image rectangles.
  Inspection and remuxing run in short-lived media children. Sparse inspection
  skips unneeded keyframe ranges. Anonymous Matroska exports are cached for the clip's
  lease and transferred in bounded chunks. `weld-remote-control` owns the recording
  archive, occupant-scoped View authorization, idle leases and explicit release;
  its host deadlines retire expired or revoked recordings. Completion waits use
  notifications. `weld-control` exposes the same operations through CLI/MCP and
  public JSON-RPC, over a generated tarpc Rust contract on the private Unix socket.
  Public adapters serialize image content for their clients; the native service
  retains its same-user credential checks and bounded request/response framing.
  Combined recording/input admission lives in the native remote-control scheduler:
  it validates the plan, establishes the recorder's monotonic origin, then schedules
  absolute offsets and relative input timing on that clock. Smooth pointer motion
  samples current progress after stalls. Recording deadlines and input ownership
  changes retire held keys/buttons; receipts include acknowledged row offsets.
- `weld-remote-control-ui` mounts capability controls into SSD's `FrameHeader`
  using child relationships. The distribution publishes the active grant's
  permissions and handles UI requests; the native control owner enforces them.
  SSD owns header geometry and the normal/persistent palettes. Bundled Lucide
  artwork uses `weld-svg` for rendering.
- `weld-svg` loads SVG assets and rasterizes them with resvg at each UI node's
  physical pixel size. Nodes share cached images by asset and size; asset changes
  invalidate them and unused sizes are retired. Artwork retains explicit colors,
  gradients and alpha; monochrome icons can resolve `currentColor` to white and
  use `ImageNode::color` for tinting. Raster allocation respects the device's
  texture dimensions and a separate CPU pixel budget.
- `weld-accessibility` owns asynchronous AT-SPI association, bounded traversal
  and filtered read-only observations. `weld-control` supplies credentialed native
  process identity, singleton-window checks and an occupant-scoped View permit
  from `weld-remote-control`. Permission and association are checked again before
  publishing a result. The control worker exposes the same query through CLI,
  RPC and MCP; application accessibility calls run outside compositor scheduling.
- `weld-access` owns in-memory session admission and revocable connection permits.
  The shared source relay checks those permits before accepting input and
  publishing frames. Revocation retires held input and presentation claims
  through the existing hoist cleanup path. Local, loopback and Iroh source
  assemblies share the authority used by native control and the emergency binding.
  See [Access sessions](access-sessions.md) for commands and validation.
- `weld-diagnostics` owns bounded typed session evidence, validated report
  bundles and conservative, deterministic explanations. It uses local monotonic
  timelines; integrations supply measurements and live consent lookups.
  Client importer registrations can carry an optional session recorder so
  presentation observations reach the correct connection. See
  [Session diagnostics](session-diagnostics.md) for commands, peer collection
  permission, privacy boundaries and current limitations.
  `ReportArchive` owns bounded report storage, authenticated ownership/role checks
  and current consent checks. Its internal lock covers archive lookup and snapshot
  replacement; permission callbacks and network I/O run outside that lock.
  `weld-hoist-core::session::diagnostics` owns collection deadlines, request budgets
  and reply validation over independent packet lanes. Iroh derives correlation
  IDs and routes these lanes through admitted connections; `weldctl` runs collection
  from its control worker. Receiver reports are scoped
  to the approved source identity, and desktop grants are queried through a weak
  authority handle so archived reports cannot retain desktop/peer lifetimes.
- `weld-sway-config` owns generated typed Sway syntax and its `lowering` module,
  which produces `weldwm-config` native configuration. `weld-config` owns shared
  provenance and diagnostics. Feature contracts live in `weld-input-config`,
  `weld-output`, `weld-tile-config`, `weld-window-config`, and `weld-ssd-config`.
  Their normal frontend graph has no Bevy, Smithay, wgpu, or native-host dependency.
  Opt-in ECS derives adapt the same owned values to runtime resources/events.
  `weld-window::rules` owns generic compiled matching; `apps/weldwm/src/config/rules.rs`
  evaluates rules and executes the distribution's cross-feature actions.
  `apps/weldwm/src/config` prepares keymaps, matchers, and decoration resources before
  publication and queues startup effects only after successful activation.
  See [Typed configuration](configuration.md) for generation, ownership, and scope.
- `weld-sway-ipc` serves desktop tree/output queries and binding-mode subscriptions on a private
  same-user Unix socket. Its bounded Tokio codec handles framing, protocol types
  own message IDs and JSON, and connection tasks serve immutable snapshots.
  Installing `SwayIpcPlugin` enables domain-owned inspection for a session:
  `weld-app` publishes outputs, `weld-window` publishes windows/workspaces, and
  `weld-tile` publishes topology/selection. Their `Last` collection systems run
  before IPC publication and retain unchanged inventories. The IPC adapter maps
  stable domain IDs to Sway nodes and global logical rectangles. weldwm assembles
  this integration and supplies binding-mode status from its config owner.
  The worker starts after native host signal masking; service teardown joins it
  and removes the socket. Host-owned child launch environments carry the endpoint.
- `weld-output` owns validated scale factors and matching for connector names,
  descriptive monitor identifiers and wildcard defaults. weldwm publishes complete
  settings through `weld-app`; the native DRM host reads EDID, resolves each output,
  and applies scale changes to protocol metrics, presentation and input topology.
- `weld-i3-quirks` consumes native tile/window contracts and supplies the selected
  i3 tree-based focus, structural movement, workspace selection, and branch-local
  close recovery. Sway layout cycles are explicit native requests by this boundary.
  It uses the shared tree and node-focus history. weldwm owns file selection,
  atomic settings/binding publication, reload and distribution effects.
  Configuration syntax and lowering live outside the runtime behavior crate.
  Rule evaluation runs in `WindowSystems::AdmissionPolicy`: it supplies initial
  plane/focus preferences and explicit workspace membership before manager
  admission. Per-occupant actions run in source order after manager ownership
  exists; late metadata matches and reloads target that window explicitly.
  `weld-tile` consumes the admission preferences, and existing tile/floating
  commands own subsequent geometry and membership changes.
- `weld-input` owns raw seat records, compiled XKB configuration, keyboard
  resolution, and repeat settings. Its optional Bevy integration owns keyboard
  and pointer shortcut matching, owner-scoped binding modes, replacement, press/release consumption
  and live-settings publication. Native hosts own the live XKB interpreter;
  application resources contain owned configuration and resolved input records.
  `AppShell` owns the cached Bevy change-detection reader for native settings;
  unchanged polls skip keymap cloning and equality checks, while actual edits
  retain semantic deduplication even between application updates.
- `weld-client` defines the runtime-independent client adapter, surface,
  buffer-lease, request, input, and bounded presentation-handoff contracts. It has no Smithay, Bevy, wgpu,
  codec, or transport dependency.
  `WindowPreference` and `InitialPresentation` share viewport negotiation and
  first-frame size gating between the phone shells.
- `weld-presenter` owns the shared Bevy execution setup and GPU-image publication
  boundary used by the desktop and phone. Native importers supply synchronized
  GPU images; publication preserves stable texture bindings and invalidates
  bindings when the imported image changes.
- `weld-core` owns Smithay, Wayland and XWayland protocol state, native input sources,
  backend event loops, DMA-BUF ownership, and native presentation adapters. It
  has no Bevy dependency.
  Native file dragging owns a compositor-originated data source and local pointer
  grab. A bounded administrative channel delivers prepared URI lists; shared
  desktop hit-test routes select targets while the native grab consumes button
  edges. An idle-sleeping transfer worker writes offered data outside the host
  loop. See [Local file dragging](file-drag.md).
  Its output-capture host binds Smithay's image-copy-capture and output-source
  protocols. Capture writes compatible client DMA-BUFs on the GPU, waits for
  foreign readers through calloop, and signals completion from a bounded GPU
  worker. Imports are retained through completion and cached by buffer lifetime.
  DRM keeps a cursor-free GPU snapshot while an output has capture sessions;
  nested capture reuses its owned composition. Requests against unchanged output
  content do not schedule Bevy renders. SHM capture retains asynchronous readback
  and optional PNG writing. The external portal backend publishes captured
  buffers through PipeWire. See
  [Screenshots](screenshots.md) for supported tools and validation.
  Its native session-lock boundary owns locker surfaces, local input isolation,
  opaque output composition and confirmation after protected DRM page flips.
  Lock subsurfaces share ordinary surface-tree import and callback handling;
  authenticated remote hoists retain their independent input and presentation.
  See [Session locking](drm-presentation.md#session-locking).
  Its gamma-control protocol owns exclusive per-output controllers and validated
  tables. Only the physical DRM host advertises it; the DRM adapter owns the
  original hardware tables and applies changes between output frame commits.
  Gamma changes do not enter Bevy or captured content. See
  [Gamma control](gamma-control.md).
- `weld-app` owns the Bevy application and render bridge, the plugin-facing
  application model, input projection, surface entities, and composition into
  a core-owned texture. Plugin APIs use Weld and Bevy types rather than
  Smithay protocol objects.
  Client labels are retained as `ClientWindowMetadata` alongside surface roles;
  labels arriving before a role wait for admission and are discarded on destruction.
- `weld-window` owns UI-independent managed-window identity, occupancy,
  geometry, visibility, stacking, focus, interaction, and presentation
  contracts, plus shared workspace identity, membership, output assignment and
  selection. Managed windows are distinct from the shorter-lived client
  surfaces that occupy them.
  `PersistentWindow` captures a source-scoped client identity and independently
  retains a vacant slot. Admission reserves the oldest eligible match per batch
  and rebinds occupancy while preserving window and workspace/tree identity.
  `WindowCommandKind::Close` closes an occupant or removes an empty persistent
  slot; presentation overrides keep their own close workflow.
- `weld-window-ui` projects managed windows into unstyled Bevy UI roots. It
  supplies reusable client-surface mounts, client-decorated and popup
  presentation, presentation arbitration, and pointer-to-window-intent
  behavior.
- `weld-ssd` supplies Weld's current opinionated BSN server-decoration scene.
  It validates the presentation contract but is optional policy that another
  shell or window manager can replace.
  Surface content lives in a bounded inner container beneath the header.
  `RoundedSurfaceClip` makes that container's laid-out shape authoritative for
  descendant surface layers, including oversized peeks and subsurfaces. The
  surface renderer resolves the inherited mask after UI layout and refreshes
  its cached material parameters only when that mask changes.
  `FrameContent` owns the rounded background in `client.placeholder` colors.
  Its backing material leaves an opening matching a mounted surface's actual
  pixel-snapped bounds, preserving client transparency while filling uncovered
  viewport space. Fully covered viewports omit this background draw. Placeholder
  features mount labels and controls with the shared node painting their backing;
  ordinary Bevy child clipping supplies rectangular bounds, while the shared
  backing and surface materials supply the rounded contour. Geometry and palette
  changes invalidate retained presentation through the material node.
  `PixelSnapPaint` aligns backing bounds and their rectangular clips after
  layout while child text/control transforms remain continuous. Surface clips
  use the same physical-pixel boundaries, keeping opaque joins between headers,
  content and native layer-shell panels filled at fractional scales. Rounded
  corner antialiasing remains in the existing shaders.
  Vacant persistent frames show the captured match with configured placeholder
  colors. Interactive persistence results feed a short, input-transparent notice;
  configured persistence palettes share ordinary smart-border and corner policy.
  SSD presentation identity includes the occupant surface, so same-update
  replacement retires the old content mount.
  Presentation owners can request `WindowShellContent` and mount their UI in
  `FrameContent`. SSD retains frame geometry, focus/persistence/urgency colors,
  output projections and rounded clipping. `weld-hoist-ui` uses this mount for
  status and reclaim/dismiss buttons; the hoist owner retains the application
  title and the admitting session's participant identity for live and closed slots.
- `weld-float` supplies conventional freeform placement, focus, stacking,
  movement, and interactive-resize policy without owning UI entities.
  `FloatBehaviorPlugin` applies interaction to `FloatingWindow` members owned
  by any workspace manager; `FloatPlugin` adds floating-first admission.
- `weld-tile` supplies native split-tree policy over durable managed windows.
  Its queryable ECS containers, ordered commands, and live `TileSettings` do not
  depend on configuration syntax or decoration/presentation crates. Each shared
  workspace has its own tree on its assigned output; retained vacancies and hoist
  placeholders keep their layout slots.
- `weld-tile-ui` projects tab/stack group frames and clickable headers from the
  tiler's geometry and active-branch facts. It uses SSD's palette, border width,
  corner radius and shadow; it publishes the frame's reserved inset to the tiler.
  Presenter measurements live in `TilePresentationMetrics`, separately from
  reloadable management settings. Nested groups share the outermost frame;
  all contained splits are gapless and leaf corner flags identify only its
  outer content corners. SSD uses those facts to suppress individual chrome.
  Header clicks use ordinary window activation. The tiler owns visibility,
  topology and focus history, and remains usable with another presentation layer.
- `weld-session` owns application-assembled service registries, packet connection
  capabilities, optional namespaced identity evidence and bounded task supervision.
  Registered listeners share per-service concurrency budgets. Outgoing operations
  retain cancellation and unclaimed-result cleanup; non-owning task handles let
  child services share application shutdown. Its dependency graph contains only
  general-purpose runtime/error/channel libraries. See
  [Session service boundary](session-service-boundary.md) for assembly and validation.
- `weld-hoist-protocol` owns the serializable, transport-neutral hoist record
  subset shared by current bindings: exact revision and session identities,
  source and destination envelopes, surface modes, and
  encoded access-unit metadata and bounded thumbnail request/reply records.
  Its `device`, `presentation` and `bootstrap` modules also own application
  catalogues, device grants, enrollment/control messages and negotiation records.
  Bindings and shells import these records directly from the protocol crate.
  It contains no compositor, application,
  codec-backend, or transport implementation.
- `weld-hoist-core` owns transport-independent hoist identities, source and
  destination relay policy, and the Bevy-free loopback binding. Its relay
  ports hide framing, serialization, native handles, codecs, queues, and wake
  integration. The relays own surface admission, session authorization,
  source-authoritative identity relocation, popup and parent relationships,
  scale reset, focus, and remote-input cleanup.
  Its `session` module owns source-session IDs, authorized catalogues, coalesced
  catalogue subscriptions, cancellable host actions and a shared thumbnail cache.
  A bounded mailbox feeds one service worker; transport listeners can attach to
  the same owner. `session::admission` supplies the bounded admitted-connection
  handoff and retires revoked or abandoned entries. Its short transfer lock is
  released before codec setup and relay servicing. Shared service drivers enforce request budgets, deadlines,
  authorization and payload validation over bounded packet lanes. Capture
  producers complete asynchronous tickets through `SessionService`. See
  [Thumbnail protocol](device-pairing.md#thumbnail-protocol).
  The device control driver owns catalogue subscriptions, hoist/release dispatch,
  diagnostic request pacing and delayed-operation handling. Receiver drivers
  publish immutable catalogue snapshots and bounded completion notifications to
  `DeviceClient`; a short read/write lock protects only snapshot replacement.
  `session::pairing` owns enrollment, invitation expiry, confirmation, grants and
  connection admission. A bounded worker serializes decisions and durable writes;
  readers use published grant snapshots. Authentication namespaces scope identity
  strings. Approval follows successful persistence; revocation retires permits
  and closes admitted connections before saving, with explicit retry after a
  persistence failure. Listener adapters supply authenticated identity,
  connection controls and private storage.
  The optional `sessions` feature owns the hoist-specific services. Applications
  create `weld-session::SessionRuntime` and supply it when binding transports.
  `session::server::register` installs enrollment and application handlers into
  an extensible registry. `session::client` owns outgoing enrollment and device
  negotiation, progress and service-driver lifetimes. `session::bootstrap` owns
  explicit-peer admission, offer/answer exchange, deadlines and losing-candidate
  cleanup. Native delivery checks transfer availability independently of encoded
  codec selection. The existing Unix socket path enforces same-user credentials
  and supports native buffers without pairing or codec setup.
  `SourceSessions` owns the admitted-source lifetime and relay handoff.
  Transport handlers yield authenticated connection capabilities; their handshake
  and packet-pump tasks stay on the endpoint's I/O executor.
  `input::InputOutbox` owns bounded input coalescing, discrete-event barriers and
  queue observations. Async writers consume it through a portable wake channel;
  the queue lock covers admission/dequeue and is released before transport I/O.
- `weld-hoist-encoded` owns transport-neutral encoded commit scheduling,
  local backpressure, resize coalescing, codec worker contracts, and atomic
  decoded-frame publication. Its default dependency graph has no compositor or
  native graphics dependency. The optional `native` integration supplies Linux
  buffer preparation and DMA-BUF publication; `vaapi` additionally supplies the
  hardware codec binding. The optional `android` integration supplies the
  MediaCodec decode-pool provider and acquired-image lease publisher.
  Port policy and publication run on the caller thread;
  native codecs run on bounded workers. Shared registration builds connected and
  pending relays; `native::registration` supplies codec workers and wake sources
  for both Unix and Iroh. `source_sessions` attaches one codec-backed relay per
  admitted client, replays the current inventory and drains cleanup before
  retirement. It consumes core's admitted-connection handoff. Bindings move control records and
  compressed access units.
  Encoded presenters can select independent surfaces or a composited viewport
  during connection setup. Composited views retain a toplevel's subsurfaces and
  popup tree, coalesce their changes through the ordinary root scheduler, and
  route viewport input to the original surfaces with pinned touch/drag targets.
  `weld-core` supplies the offscreen Vulkan compositor and reusable DMA-BUF
  targets; the VA-API backend prepares that capability before surface admission.
  Composition completes before encoding, and the encoder retains its target
  until the corresponding packet completes. Backend input preparation currently
  waits for GPU completion before handing the target to VA-API. Local DRM presentation and offscreen
  composition share the native render-target imports and ownership barriers.
  Iroh exchanges this preference through both development bootstrap and paired
  session setup. The phone requests composited views; desktop and XR retain
  independent surfaces by default.
- `weld-hoist-local` owns the Linux-local Postcard/Unix-seqpacket binding,
  SCM_RIGHTS native-buffer transfer, optional opaque encoded-media binding,
  and source/destination relay ports. It depends on core's native import
  capability but has no Bevy dependency. Its `encoded-vaapi` feature is
  optional for native-only library consumers.
- `weld-hoist-iroh` owns the authenticated Iroh endpoint host, peer
  connections, endpoint-ticket rendezvous, bounded Postcard framing, and the
  independent QUIC control and encoded-media streams. Portable peer handles feed
  shared encoded registration; Iroh and Tokio objects stay inside the binding.
  Its default graph is compositor-free; optional native integration adapts host
  wake notifications.
  Paired desktop connections supply an independent packet lane to core's shared
  service driver. Its pairing integration supplies Iroh identity evidence,
  dialing links, stream setup and the existing private trust-file format.
  The incoming Iroh handler supplies connection handles and an opaque selected
  service identifier to the shared supervisor. Advertised identifiers come from
  the registered handlers. `IrohHost::bind_registered` accepts an application's
  own service set; `connector` supplies a pinned dial target for shared outgoing
  operations. The default host assembles the existing hoist services.
  Its adapter opens packet/media lanes and supplies authenticated identity;
  core owns both incoming and outgoing session negotiation, service execution and
  retirement. Shared supervision also owns diagnostic request loops; Iroh supplies
  their stream-open/accept adapters and authenticated archive routes. Diagnostic
  consent is supplied explicitly when attaching a source peer.
  Its opt-in ADB carrier routes bounded encrypted QUIC packets over loopback
  TCP tunnels without changing those peer streams. A private link manager owns
  socket lifetimes, unique route IDs, pending-link limits and failure isolation;
  development launchers own ADB mappings. The Godot receiver selects this path
  through the same saved-profile API. No USB-specific input, codec or relay
  implementation is added. See [ADB hoisting](iroh-hoisting.md#opt-in-adb-byte-stream-transport).
- `weld-hoist-ui` owns source placeholders, reclaim and closed-tombstone UI.
- `weld-hoist` owns Bevy window-family admission and reclaim orchestration. It
  also owns the process-local endpoint registry used to select an endpoint for
  each new family. It does not own client buffers, ordinary receiver
  presentation, a network transport, or a media codec.
- `weld-media` owns transport- and platform-neutral media identities and
  encoded payload contracts. An access unit owns immutable `Bytes`. The Iroh
  writer hands the header and payload to QUIC as separate owned chunks with
  unchanged wire framing. A completed write returns queue capacity, while the
  underlying payload owner can live through retransmission. Its additive `decode` feature owns bounded,
  stream-affine worker execution with backend-defined requests and outputs.
  It owns no native graphics API, codec backend, transport, Smithay, or Bevy
  object. Consumers of only the media records do not enable worker dependencies.
- `weld-media-shm` owns Linux shared packet storage. The local encoded
  receiver maps size-checked immutable descriptors directly. A separate
  `OutputPool` reserves disjoint ranges for a trusted child, retains retired
  mappings through the final reader and signals returned capacity.
- `weld-media-process` supervises [Linux media workers](media-workers.md)
  launched from the running `weldwm` binary. Each encoder backend and each
  active desktop decode lane owns a child. Probing and recording inspection
  use short-lived children. Private tarpc requests and descriptor transfers
  carry buffer registrations, shared output grants and completion metadata.
- `weld-media-vaapi` owns Linux FFmpeg/VA-API capability discovery and hardware
  media stages behind `weld-media` contracts. FFmpeg and libva types do not
  cross that boundary. Desktop decode pool threads supervise children that
  run the native processor. Standalone clients can use the processor directly.
- `weld-media-android` owns FFmpeg/NDK decoding to acquired native-image leases.
  Its single-producer target and retained ImageReader ownership are independent
  of Godot, transport and the decoder context lifetime. Both the diagnostic probe
  and Godot's Android provider use it. Portable codec configuration lives in
  `weld-media`'s light `config` feature.
- `weld-video-gles` supplies the Linux VA-API and Android MediaCodec providers
  and native-image import onto a WGPU 30 GLES device for the Dioxus probe and
  Weld Station. Importers retain native images through GPU completion. The
  Android conversion C source is also compiled by Weld Mobile's Bevy importer.
  This standalone package is checked through its consuming applications.
- `apps/weld-connect` assembles the Dioxus Native/Blitz client for Linux and
  Android. Its session worker owns pairing, catalogue requests and the portable
  Iroh/client runtime; typed routes and CSS modules own presentation. Stream
  widgets consume the shared bounded mailbox and GLES importer, and forward
  touch through Weld's existing surface-input contracts. See
  [Native Dioxus client](#native-dioxus-client) for launch and validation details.
- `apps/android-platform` supplies the shared native activity for Weld Station
  and Weld Mobile: Google Code Scanner, pairing-link confirmation, explicit
  clipboard access, Android Back, insets and immersive-mode control. Each app
  retains its package identity, private state and activity subclass.
- `apps/weld-mobile` assembles a Bevy Android receiver proof around the portable
  Iroh/client runtime and Android decoder. Its GLES adapter converts acquired
  images into a reusable GPU texture on Bevy's device and returns native-image
  leases behind release fences. The first shell presents one root window with
  native touch input and host-selected pointer fallback. Development enrollment,
  supported paths and remaining phone integration are recorded in its
  [README](../apps/weld-mobile/README.md).
- `weldwm` is the standard distribution. It requests a backend, configures the
  `WeldApp` returned by the builder with plugins and shortcuts, and supplies
  the executable. It is one possible assembly of the reusable crates, not the
  owner of their implementation.

The graphical distribution is now the tiling-first weldwm target. Its
configuration plugin owns file selection, diagnostics and reload coordination;
`weld-sway-config` owns Sway interpretation, and `weld-i3-quirks` owns the
selected tree-navigation policy.
Subsystems own their typed settings and application
semantics. A validated candidate replaces the configuration plugin's shortcut
set and tiling settings through typed resource borrows in one system invocation, without replacing
the layout tree or client occupancy. Invalid candidates leave the working state
alone. This is not a generic config framework or full Sway compatibility; see
[weldwm tiling](master-tiling.md) for the current subset and limitations. The
session-only headless host remains separate from this graphical policy assembly.
Graphical weldwm resolves an explicit path, environment/XDG config, or the
working directory's development example; see [configuration discovery](master-tiling.md). Its development example
bindings live in `examples/master.sway.config`, including
launch, exit, hoist and output diagnostics. Shortcut support installs no key
defaults; hoisting and the overlay accept typed requests instead. `ShellCommands`
queues host effects without binding keys or executing configuration at load time.
Weld-only commands use a `weld` prefix within ordinary Sway command spelling;
no parser grammar fork is needed. Reserved DRM virtual-terminal switching stays
separate from distribution bindings.

Tiling management uses ordered focus recovery, preparation, buffered-command, distribution-action
and layout sets. Queries and typed resources declare policy access; deferred
structural edits finish at the dependent schedule boundaries. weldwm emits ordered
shortcut events, and tiler observers publish each operation's topology, layout and
focus effects before the next shortcut is resolved. weldwm never calls into an
exclusive tiler flush. Unchanged frames skip layout; layout traverses borrowed
child edges and updates geometry only when values differ.

`weld-window` publishes `WindowFocusChanged` after accepted selection changes.
`weld-tile` records leaves and their ancestor branches in `TileFocusHistory`.
Split and collapse operations preserve the affected branch's position in that
history, including when an inactive branch loses its last-focused leaf.
The i3 policy descends through each branch's most recently selected direct child.
It retains the selected leaf's ancestor path so close recovery can search its nearest surviving
branch before tiler pruning collapses containers. Structural edits refresh this
path during final management layout, before UI reconciliation can remove vacant
windows. History includes retained vacant slots; client keyboard focus
still requires a live mapped occupant. `TileSelection` holds an explicit structural
container target separately from `FocusedWindow`, which retains the client leaf.
`TileSelect` validates a tree selection and descends branch history to its client.
The tiler projects membership through `WindowGroupSelected`; SSD and group headers
use that marker for focused colors, including post-picking selection changes.
Initial tree admission, geometry and group-frame facts precede presentation claims,
so new windows start with their resolved decoration style.
i3 chooses parent/child and directional targets, while
native operations apply group resize, orientation, close and workspace transfer.
Window activation and workspace changes reset structural selection; reconciliation
clears retired groups. Tabbed and stacked containers retain ordered children,
split proportions and their last split orientation. Their selected branch comes
from that same history. Hidden branches retain mapping and occupancy while local
frame demand pauses. Management and post-picking reconciliation finish before
client focus and activity publication. Directional cross-output movement remains
a subsequent slice. Floating windows
share workspace ownership and selection, while `FloatingWindow` selects the
freeform geometry plane. Mode changes preserve identity, occupancy and hoist state;
the tiler records the former slot and last floating geometry for return.

The window domain owns `Workspace` entities and the non-cascading Bevy
`WorkspaceMember` and `WorkspaceOutput` relationships, whose inverse collections
are maintained automatically. `FocusedWorkspace` remains meaningful with no
selected window. The tiler adds a `TileWorkspace` tree on the same entity and
validates layout/membership transfers together. Native neighbor selection stays
within its tree. Local visibility changes preserve client occupancy and hoist
presentation overrides. Window visibility now publishes local frame demand;
capture integrations must publish their own active consumer claims.

The i3 plugin owns workspace naming, initial output assignment, one visible
workspace per output, switching, empty-workspace retirement, and branch-aware
selection. Sway `workspace NAME output ...` directives supply ordered connector
preferences for creation, including primary/nonprimary and number fallback.
`StickyWindow` is a durable window preference. i3 transfers sticky floating members
to the newly visible workspace on the same output before hiding the previous
workspace, through the tiler's ordinary membership transfer. A deferred focus
step preserves focused sticky windows without letting unfocused arrivals steal
the destination's remembered selection. Vacancy and hoist ownership are unchanged.
Existing workspaces retain their outputs on switch or configuration reload.
Output removal preserves populated workspaces and rehomes them through policy;
logical-output ECS tests do not add physical connector hotplug support. See
[weldwm workspaces](master-tiling.md#workspaces) for the supported commands and limits.

`weld-i3-quirks` chooses movement destinations and when to regroup or flatten
splits. `weld-tile` validates and applies `TileTreeEdit` reparent, wrap and flatten
operations, preserving bidirectional edges, node identity, weights and history.
Validation rejects stale or foreign-owned targets, cycles and depth overflow before
mutation. Empty source groups are retired; explicit unary groups survive movement.
`TileTreeChanged` runs after deferred topology publication so history and close
recovery see the new ancestry before the next queued action. The i3 continuation
after workspace wrapping and its flatten pass complete inside that same ordered
action batch. A rejected edit terminates its continuation. Layout and client
resize publication remain shared with native tiling.

Native tile requests and behavior events deferred until workspace admission use
one bounded Bevy command queue, preserving their original order. Sway lowering
accepts a typed distribution-command extension; weldwm owns `weld` commands and
shell effects. `exec`, `exit` and `reload` lower into native distribution actions.
Feature-owned configuration contracts assemble into `weldwm-config` without
depending on a configuration frontend or rendering backend.

Dependencies point inward: `weld-core` implements the local Smithay adapter
through `weld-client`; `weld-app` depends on both; `weld-window` depends on
`weld-app` and `weld-input`; the UI and floating-policy crates depend on the window domain
rather than on each other; and the distribution composes the complete set.
The i3 interpreter uses native window pointer settings, with `weld-float` needed
only by its integration tests.
Core, hoist protocol, and hoist core must not depend on Bevy, and application
or policy crates must not depend directly on Smithay. A custom distribution can retain
`weld-window` while replacing `weld-window-ui`, `weld-ssd`, `weld-float`,
`weld-hoist`, or any combination of them, or build a different application
host while retaining the native backend and protocol machinery.

Core uses `weld-input` without its Bevy feature. Both native input backends
resolve physical events before shell filtering, and core publishes the same
compiled map through Smithay. Keymap changes wait for held keys to release and
apply between input batches. `weld-app` retains client routing, refresh-paced
input buffering, Bevy/Leafwing projection and the DRM-specific VT policy. It
re-exports the binding API for existing plugin consumers.

Each connected hoist client owns one logical input seat shared by all of its
windows. The desktop retains its own seat. `ClientRuntime` stamps trusted
adapter effects with `ClientInputController` (registered adapter plus connection
number); the peer does not transmit or choose this host identity. The paired
desktop adapter supplies separate connection numbers for its multiplexed peers.
Remote focus goes directly to the native adapter and leaves the desktop's
keyboard route intact. Relays continue authorizing every target surface and
hoist session before producing input effects.

Core separates logical controllers from application-visible seat contexts. A
Smithay bind hook supplies a stable private context for each (client connection,
advertised seat). Native peer routing waits for both keyboard and pointer bindings
so focus and grabs share a context; otherwise it uses that application's original
desktop context. This supports
first-seat-only applications without disturbing unrelated applications. When a
client drops its desktop devices and keeps a single peer keyboard and pointer,
local takeover can borrow that context under the same ownership and grab rules.
On peer retirement, Weld releases its holds and advertises the desktop seat
again to that client so it can rebind. Repeated recoveries replace the previous
private desktop announcement. Each
context owns focus, button/key holds, popup grabs, repeat policy and cursor intent.
Both routes use the same native delivery code.

Fallback ownership changes between input sequences. A held key, button, gesture,
finger scroll or protocol grab prevents another controller taking the context.
Explicit focus or an intentional interaction can take over an idle context;
passive hover and late leave/release events preserve the other controller's focus.
Rejected presses suppress their later repeats/releases. Native bindings arriving
during a fallback hold become eligible after the hold ends. A single-seat
application still has one effective focus at a time; overlapping controllers are
arbitrated. Different native contexts remain independent. The current shell
hoists a whole application connection; a core regression also exercises two
Kitty OS windows on one connection with different controllers.

Clipboard storage belongs to the logical controller. A Smithay selection hook
groups data devices while keeping grab and focus authorization on their stable
input context. On handoff, devices move groups and existing selections stay
with their original group. Selection focus tracks its owning context so an
inactive application's handoff cannot clear another application's clipboard
focus. Source destruction clears its original group.

Remote logical seats start inside the host. Input routing publishes a filtered
seat global to each target application connection when that controller first
addresses it. The global shares the controller's input and clipboard storage;
its lifetime ends with the application connection or controller. Existing
first-seat fallback remains available while native bindings arrive. Ordinary
desktop connections discover only the desktop seat, so clipboard helpers using
an unspecified seat consistently select the desktop clipboard. Both data-control
protocols continue resolving an explicitly bound seat to that logical seat's
selection. The native protocol regression exercises fresh and long-lived
clipboard readers alongside remote input, distinct clipboard offers and cleanup.

State remains accessible during synchronous Smithay callbacks; cell borrows end
before delivery. Remote keyboards use compositor-owned repeats and the configured
legacy fallback. Keymap reload waits for all held keys. Activation remains set
while any context focuses the toplevel. Disconnect releases input, retires peer
devices/globals and returns borrowed desktop contexts. Dead client contexts are
removed from Smithay's registry. Existing protocol resources retain the selection
association needed for late destruction.

The phone sends contact IDs, down/motion/up/cancel and frame boundaries through
the shared runtime and ordered input channel. Each contact retains its original
surface/layer and coordinate transform. Host routing allocates bounded native
slots per input context and chooses native `wl_touch` when the app binds it,
otherwise one primary-contact pointer fallback. Mode and context remain pinned
until the gesture finishes, including late seat bindings. Touch holds participate
in controller arbitration. Retirement, disconnect and phone lifecycle/mapping
changes cancel contacts; destroying a subsurface also cancels its context.
Wayland cancellation applies to the whole native context, while transport
ledgers retire their target-scoped records. Adjacent motion may coalesce only
for the same contact and target, with frame/lifecycle events as barriers.
Raw DRM touchscreen ingestion, touch DnD and text/IME remain separate work.

Tests cover native seats, first-seat fallback, late binding, overlapping
holds, independent applications, clipboard handoff and real shared-process Kitty
input. Binding interfaces demonstrates readiness, not full toolkit multi-seat
correctness; application-level checks remain useful.

The local, Iroh, and loopback bindings enter the same relay implementation.
Loopback contributes in-process queues and buffer-lease relay;
the local binding contributes Postcard, Unix descriptors, DMA-BUF or
SHM import/export, and calloop wakes; and the Iroh binding contributes QUIC
connectivity, framing, and network wakes. Both encoded bindings use the same
`weld-hoist-encoded` ports rather than implementing another client-surface or
codec lifecycle.

`weld-media-vaapi` uses FFmpeg's H.264 and AV1 VA-API codecs for production.
`weld-vaapi` owns capability queries, owned DMA-BUF records and
modifier-constrained VPP output behind a safe Rust API. Its private libva ABI is
generated from system headers; it contains no codec implementation. Both vendored
cros crates and their retired comparison tools have been removed. FFmpeg owns CPU
uploads and decoded-frame synchronization/DRM mapping. The allocation boundary
and hardware evidence are recorded in [FFmpeg consolidation](ffmpeg-consolidation.md).

FFmpeg owns a DRM hardware-frame context for source DMA-BUFs, derives one
VA-API device per encoder worker, supplies it to `hwmap`, and converts RGB into
limited-range NV12 with `scale_vaapi`. One persistent encoder and decoder pair
belongs to each media stream generation. Encoder and filter time bases are
microseconds, matching the transport timestamp. Both hardware encoders use
`async_depth=1`, no B frames, a one-second CBR reservoir, and a capacity-one worker;
the hardware round-trip example rejects a driver or FFmpeg build that does not
emit exactly one packet for each submitted frame. This lets Weld retain the
source client-buffer lease until its matching packet exists without an
unbounded delayed-frame table. The CBR reservoir controls rate accounting; it
does not add a software frame queue or frame reordering.

Packed CPU input crosses the process boundary in a sealed file. The child
reads it into a pixel vector, transfers that vector into a read-only FFmpeg
buffer, uploads through a persistent VA-API frame pool and maps into the same
DRM input graph. The mapping retains the uploaded frame through filter use.
An encoder worker creates a direct VPP context only for source-image dumps.

Encoded source admission is paced in `weld-hoist-encoded`, independently of
local composition and identically for local and Iroh transports. A presenter's
`SetPresentation` preference selects the encode cadence, clamped only when the
backend supplies an operating ceiling. The VA-API backend defaults to 60 fps
without a presenter preference; that bootstrap is not a ceiling. Explicit 90 or
120 Hz claims configure both source admission and FFmpeg at that rate. The
validated 1..1000 Hz protocol range is not a promise of hardware throughput;
device-specific cadence limits have not been probed. Full capability/answer
feedback to the destination remains separate. Requested and accepted rates,
and the settings of each successfully opened encoder generation, are logged
on the source under `weld_media_diag`.

Cadence is frozen with bitrate and extent for each admitted multi-layer batch.
A changed cadence replaces the encoder generation on the next admitted buffer
replacement, after existing prepared jobs finish; simultaneous bitrate/size
changes share that replacement. MilliHz preferences become reduced FFmpeg
rationals without rounding to integer fps, while timestamps retain their
microsecond time base. The GOP remains 32 **frames**, not a fixed duration, and
the bitrate allocator is unchanged: higher cadence at the same target bitrate
means fewer nominal bits per frame and more keyframes per second. The AV1
8 Mbps per-stream workaround remains in force.

Frame slots are per surface-tree snapshot, not per input event or layer. New
commits replace superseded not-yet-encoded content with the existing complete
inventory merge; encoded reference dependencies are never discarded arbitrarily.
The first pending frame can start immediately, subsequent admissions follow the
selected cadence, and missed whole intervals do not accumulate catch-up credits.
No work is generated for an idle surface. Caller-driven adapter deadlines reduce
the shared native runtime's dispatch timeout, so the final coalesced frame does
not wait for another client commit, input event, local redraw or 1s maintenance
tick. Worker completion and transport-capacity wakes remain responsible for their
own blockers. Finite cadence exclusions retain weighted-scheduler service debt;
fully excluded groups do not accrue starvation age.

Input and cursor traffic is not paced by video admission. Explicit callback
claims are clamped to the accepted rate, while a rate-less claim keeps the
source-output fallback (VA-API encode bootstrap defaults to 60 fps).
This does not force application commit cadence: other presentation owners and
clients committing without frame callbacks can still produce more work.
Paused streams retain bounded latest unobserved buffer leases for correct resume;
they have no periodic encode deadline. Full unmaps discard unpublished pixels,
preserve intervening control order, and suppress cancelled in-flight output;
in-flight source leases still await codec completion. Unmaps carrying retained
buffer inventory drain their ordered dependencies without a cadence wait,
retaining the last active encoder cadence across pause/release instead of
rebuilding at the bootstrap rate.

This corrects measured overproduction: a large headless Blender window supplied
about 210 encoded frames/s to a receive/decode path completing about 140-150/s,
reaching 126 pending **destination media frames** and roughly 1s pre-decode wait.
The normal source also overproduced, with a smaller measured backlog. Adaptive
lowering and recovery of the selected rate based on observed encode/decode
performance, aggregate codec throughput budgets, and destination rate-feedback
UI remain separate slices. An advertised/configured ceiling is not a guarantee
that every resolution or concurrent workload can sustain it.

`weld-hoist-encoded` owns an optional bitrate actuator for live layer streams.
Its weak `EncoderRateControl` is safe to retain in the thread-safe concrete
local/Iroh endpoint handles; only the host selects settings and submits codec
work. Requests coalesce, prepared jobs keep frozen settings, and bitrate changes
use the same serialized generation replacement as extent changes. Short control
locks never span codec work. Requested/submitted/applied revisions distinguish
intent from matching codec output, not remote presentation or measured bitrate.
Retirement removes control entries and owner closure invalidates handles.
VA-API supports lowering and restoring the validated startup rate by constructing
a replacement encoder, not by mutating a live context. The distribution now
injects one host-owned `SharedBitrateBudget` across its encoded source streams;
custom multi-port distributions can share the same handle. It distributes desired
encoder targets by activity-weighted presentation group and buffer area, outside codec and
transport ownership. It does not police wire throughput or adapt to congestion.
Trusted activity is shared with queue scheduling, but quality holds and atomic
focus settling suppress repeated encoder replacements. Input timestamps do not
change structural inventory; allocation follows the complete authorized input
batch, before admitting another encode. Expiry uses ordinary shared-budget work,
not a new timer or synthetic client commit.
See [shared encoder targets](shared-bitrate-targets.md) and the
[streaming-budget plan](remote-budgeting-plan.md).

Hardware-device ownership is per worker rather than per stream generation. The
encode worker opens one FFmpeg DRM device and derives one FFmpeg VA-API device;
each lazily created decode worker opens one FFmpeg VA-API device.
Generation-specific filters and codecs retain references to those devices
instead of reopening the render node during resize. The `weld-vaapi` VPP converter
owns one additional VA display in each worker. The retained-output hardware tests exercise buffers after codec and converter retirement.

Encoder coded extents come from the selected VA profile and entrypoint's
reported minimum and maximum surface attributes. Missing AV1 minima use a
guarded 128x128 fallback established by the radeonsi failure; a missing H.264
minimum means no padding. Visible geometry above the maximum fails before the
codec opens. Smaller valid windows retain exact transported visible geometry
while `pad_vaapi` expands only their coded NV12 storage.
AV1 coded dimensions are then rounded upward to even numbers and checked
against the maximum again, avoiding an observed Mesa VCN padding-bound defect.
This does not change visible geometry or H.264 sizing. Driver evidence,
upstream status and guard removal criteria live in
[VA-API workarounds](vaapi-workarounds.md).

Run the opt-in offscreen H.264/AV1 tests documented in
[FFmpeg consolidation](ffmpeg-consolidation.md). Select `weldwm` alongside the
media crates to preserve the desktop dependency feature graph.

The decoder selects FFmpeg's native H.264 or AV1 parser so its `get_format`
callback can require VA-API output. A decoded AVFrame stays alive while Weld
maps it through FFmpeg to a synchronized DRM PRIME descriptor and synchronously
VPP-converts it into modifier-constrained XRGB storage at the authoritative
transported visible extent. Separate NV12 R8/GR88 layers normalize to Weld's
two-plane NV12 import without changing offsets or object references. Duplicating
an exported descriptor alone is not considered
sufficient lifetime because FFmpeg may recycle the underlying decode surface.
Only the fresh XRGB allocation escapes the media worker.

The decode pool is reusable separately from that native implementation through
`weld-media`'s `decode` feature. `DecodeJob` exposes only stable job/frame identity;
`DecodeProcessor` owns its concrete request and output representations. Its
factory creates each processor on its worker thread, and the processor need
not implement `Send`. Only requests and outputs cross the queue boundary. The
pool itself remains movable between host threads. Existing limits, stream
affinity, FIFO pipelining, retirement acknowledgements and wake behavior are
shared rather than reimplemented by a platform frontend.

This is a low-delay execution boundary: completing a job must make bounded
progress without requiring a future submission, and there is no idle decoder
polling. Backend outputs must retain their storage independently of subsequent
decodes, retirement or backend destruction. Unpublished outputs may be dropped
after the backend, so releasing them must not require that backend to remain
alive. These are backend obligations, not a claim that arbitrary
FFmpeg buffering or an Android MediaCodec output index satisfies them.
The portable media, encoded-port and Iroh libraries check for Android ARM64.
Godot's separate workspace consumes the media configuration and Linux/Android
native decoders for a bounded AV1 fixture and a multi-window Iroh receiver
using the shared decode pool. Its playback and GLES/EGL presenter are shared,
with platform-selected decoder/native-buffer providers. See
[Godot native video](godot-native-video.md) and
[decoder reuse and follow-ups](receiver-decoder-pool.md#portable-execution-boundary).
The Godot receiver coordinator owns a `ClientRuntime` above its registration.
Desktop input enters a separate bounded mailbox, with displayed-frame geometry
and no native leases; the shared runtime owns route capture and adapter effects.
Godot objects stay on the main thread, where a typed Rust node owns event
extraction, physical-hold reconciliation and cursor presentation. GDScript only
wires the presented control; it does not own input policy or a cursor protocol.
See [Godot input](godot-hoisting.md#desktop-input).
One session owns the receiver, shared input mailbox and bounded surface
inventory. Rust projects that inventory into per-layer Godot views with
independent, generation-keyed GPU presenters; it does not create a transport
or decoder pool per window. Godot scenes currently arrange the window hierarchy
and native composition layers. Rust owns decoration and input-focus feedback.
The XR scene configures a separate native Rust pointer node with typed player,
controller and presentation references. It projects one right-hand aim ray
through the displayed quad into the same image rectangle and input mailbox;
it owns analog hysteresis, press retry/suppression and tracking/focus cleanup,
not a second transport or decoder. Generation/epoch tokens contain no native
leases. Only one desktop or XR input source may own a player. Godot retains
headset presentation and runtime tracking/model support; XR Tools is unused
and removed. See [XR input](godot-xr.md#right-hand-input).

`DecodeBackend::Output` and `DecodedFramePublisher::Buffer` bind the decoder to
a caller-owned publication adapter without making native buffers a protocol
type. The shared receiver retains decoded outputs until all layers of their
commit are ready. Only then does the publisher construct ordinary
`ClientBufferLease` values. Cancelled outputs drop without import. The publisher
also supplies its matching app-side client importer marker, so registrations
cannot independently choose an incompatible intake marker.

The Linux `DecodedDmabufPublisher` preserves core's external import, lease and
cache-removal path. Leases retain their own native state beyond publisher/port
lifetime. Destination-owned buffer/use IDs are allocated before publication;
a failed publication may consume IDs but never reuses them. A publication error
discards all results from that poll, including earlier complete commits, and the
destination relay disconnects, releasing the remaining unpublished outputs.
`EncodeBackend::prepare_input` similarly hides source access from scheduling:
the Linux backend copies SHM pixels or retains a DMA-BUF consumer until encoding
completes, without changing the existing source-lease release point.

`IrohNotifier` is a cloneable fallible wake callback, invoked after queue locks
are released. Linux adapts its existing eventfd notifier; other hosts supply
their own wake mechanism. This changes neither Iroh queue admission nor the
independent control/media tasks. Android checks establish compilation and the
absence of compositor dependencies, not network execution on Android. Separate
device probes and the Godot fixture validate native decoding/presentation. The
[Godot live viewer](godot-hoisting.md) uses the same registration and pool with
a native-image publisher; physical phone tests establish one live AV1 window
and source-restart reconnection, not XR runtime initialization.

FFmpeg and `weld-vaapi` own separate VA displays on the same render node.
Frames cross that boundary through PRIME; both owners remain alive until the
synchronized conversion completes.

The FFmpeg hardware-context integration owns raw AVBufferRef, AVFrame, AVPacket,
codec and filter-graph lifetimes in `weld-media-vaapi::ffmpeg`. The direct libva
boundary lives entirely in `weld-vaapi`: display, configuration, surface, context,
parameter-buffer and mapped-image guards enforce cleanup and parent lifetimes.
Every unsafe operation documents its validity argument. Codec-specific padding
policy stays in `weld-media-vaapi`, outside the device utility.

The local encoded binding carries raw H.264 access units or low-overhead AV1
OBUs in sealed descriptors on a media seqpacket channel separate from control.
AV1 is currently capped at the validated 8 Mbps operating point because a
64 Mbps radeonsi experiment reset the VCN context. H.264 defaults to 16 Mbps.
This is a backend safeguard, not an AV1 limit; see [VA-API workarounds](vaapi-workarounds.md).
There is no software fallback. Source DMA-BUF leases complete after hardware
encoding, while decoded DMA-BUF leases remain live through destination GPU
use. Decoder output allocation is not yet pooled, so the current path still
allocates and exports one destination surface per frame.

The presentation split follows Bevy UI's separation of raw UI infrastructure,
unstyled reusable behavior, and opinionated Feathers scenes without depending
on Feathers itself. `weld-app` supplies the raw client-surface rendering
primitive; `weld-window` is the UI-independent application domain beneath the
analogy; `weld-window-ui` supplies reusable Node-based presentation behavior;
and `weld-ssd` supplies one styled BSN composition. Domain systems never query
SSD scene markers. Weld does not currently enable `bevy_ui_widgets`, because
its input-focus and dispatch plugins must first be reconciled explicitly with
compositor keyboard focus and global shortcut routing.

Distributions normally construct Weld through `WeldApp::builder()`. Building
resolves and opens the native backend and GPU first, then returns a wrapper
around the real Bevy `App`. The distribution may add ordinary Bevy plugins,
systems, and resources before calling `run()`. `ActiveBackend` is inserted
before plugin construction, and `WeldAppExt` lets any standard Bevy plugin
inspect it without requiring a separate Weld plugin trait. The low-level
`HostBuilder` and `ApplicationHost` contract remain available for non-Bevy
hosts. `HostPolicy` supplies policy and `CompositionHost` supplies optional
rendering/capture, borrowed sequentially from that one owner. Backend module
entry points are implementation details.

Presentation-free assembly uses `weld-core::runtime::HostRuntime`.
The explicit `--backend headless` assembly bypasses `WeldApp`; it does not
instantiate a no-op renderer or an invisible nested window. Calloop, the
Wayland adapter, optional GPU import capability and a virtual output remain
alive without local presentation. All three assemblies use `NativeRuntime`'s
outer loop, display/client ownership, signal and readiness registration, ordered
client effects, child maintenance and independent presentation demand. Nested/DRM drivers retain
their native event ordering, local callback ledger, presentation deadlines, cursors and GPU submission.
Logical outputs remain separate from native attachment resources and availability.
Startup logical sizes configure once through native
constraints. Presenter claims drive per-root frame callbacks through one shared
scheduler, independent of local composition and buffer-consumer release. No
presenter means no periodic draw opportunities. SHM-only startup is valid without a
Vulkan adapter. `HostRuntime::with_policy` runs policy without drawing an output;
capture without a presenter fails explicitly. Adapter/wake registration is available to library consumers,
and the headless distribution installs a pending Iroh source before running it.
Authorization wakes the ordinary relay, whose constructor-time `AllToplevels`
policy admits existing and future mapped windows with one session per toplevel
and owner-session popups. Latest-state replay includes static windows; no
pre-admission media queue exists. Core has no hoist-specific lifecycle branch.
Reconnect and retained presentation preferences remain a separate follow-up.
See [Headless application hosting](headless-host.md).

`weld-app` represents application-visible outputs as `WeldOutput` entities.
`OutputGeometry` carries pixel size, logical scale and nominal presentation rate. `OutputPosition` locates
the output in compositor-wide logical space, while the separate
`OutputPlacement` carries its scale-independent physical footprint in
millimeters and records whether those dimensions were measured or assumed.
One entity is currently marked `PrimaryOutput`.
Hosts publish `OutputGeometry` together with every `WeldOutput`; tiling roots
wait for that geometry before initializing their layout bounds.
The shell's composition camera relates to it through `RendersOutput` and
`OutputCompositionCamera`, giving plugins a Bevy entity to use with
`UiTargetCamera` without exposing a native texture or wgpu handle.

Plugins may continue to spawn ordinary UI roots without selecting a camera.
Weld marks the primary output's composition camera as Bevy's
`IsDefaultUiCamera`, so normal UI targets the current compositor output
automatically. Output-specific roots select another output's camera with
`UiTargetCamera`; exactly one composition camera remains the default for
otherwise untargeted plugin UI. Weld's narrow Bevy patch also propagates the
scale of each manual texture-view target into that camera, leaving global
`UiScale` at `1.0`.

Managed windows carry a `WindowOutput` relationship, and `WindowGeometry` is
expressed in that output's local logical coordinates. `weld-float` assigns new
unassigned windows to the primary output, preserves explicit assignments, and
places each newly managed window within its assigned `OutputGeometry`.
Thereafter geometry remains manager-owned and is not clamped after movement,
output resize, scale change, or orphan adoption. A window may therefore remain
partly or entirely outside an output until explicit recovery policy exists.
Changing `OutputPosition` does not disturb local window layout.
`WindowOutputIntersections` is derived from globalized window and output
rectangles after management runs. The primary CSD or SSD root remains the
authoritative presentation and keeps its entity and original camera target
when the window is re-homed. An output-targeted secondary projection of that
scene and its popups is maintained for every other intersection. This keeps
active pointer targets stable and prevents a re-home from temporarily placing
two copies on one camera. A floating window is re-homed when its center enters
another output; its local geometry is converted so the global position does
not jump. Intersection derivation currently scans managed windows each
application update; change-filtered topology invalidation is a later
optimization.

Exact intersection membership is forwarded to Smithay as `wl_output.enter`
and `wl_output.leave`. Client preferred scale follows the highest-scale
intersection, with an eight-logical-pixel penetration threshold before moving
from an existing lower-scale output to a newly intersected higher-scale output.
Popups currently inherit their root toplevel's membership and preferred output;
independent popup geometry policy is deferred.
All projections sample the same current client buffer, so mixed-DPI output does
not retain temporally different surface versions.

If an assigned output entity disappears, `weld-float` preserves the durable
window and its stacking, reassigns it to the primary output, and leaves its
local geometry unchanged even during an active move or resize interaction.
When no unique primary output exists, floating admission waits rather than
inventing an origin or silently claiming the window.

Core owns a process-stable `OutputId`, immutable `OutputHead` connector facts,
dependency-free logical geometry, a revisioned validated `OutputLayout`, and
collision-aware `OutputTopology`. An output head carries its connector name and
optional EDID physical dimensions separately from mutable logical layout.
Pointer collision and portals follow shared edges in the logical layout.
Measured footprints remain available for diagnostics and calibrated layout;
missing dimensions use an explicit mode-derived 96-DPI footprint. EDID can
still be inaccurate.
The output domain is independent of a physical presenter. Logical layout,
physical footprints, collision portals, scale selection, output intersection,
and camera targeting remain Weld policy that a native adapter consumes. The
nested host supplies one host-window output. The standalone DRM host enables
all usable desktop connectors on the selected GPU at startup, chooses the first
internal panel by stable name as primary, and centers that primary below the
other outputs. Dynamic connector hotplug remains deferred.

The DRM adapter uses Smithay's `DrmOutputManager` and `DrmCompositor` for CRTC,
mode, swapchain, plane, atomic commit, page-flip, pause, and activation
lifecycle. One physical-desktop owner retains the manager and every output
compositor. Weld implements only the renderer seam that binds each
Smithay-leased explicit-modifier DMA-BUF to its matching Bevy output target.
Outputs whose deadlines align share one Bevy RenderApp pass; other outputs
remain independently paced. It does not use
Smithay's desktop window model or restore the removed low-level presenter. See
[Direct DRM presentation](drm-presentation.md) and the
[DRM output adapter plan](drm-rendering-improvement-plan.md).

DRM presentation waits for pending surface ingress and any required policy
update before rendering. Smithay may request Bevy composition for swapchain
repair or a software cursor, so even those redraws must see the current surface
snapshots before consuming staged DMA-BUFs. The dispatch timeout uses the same
gate to avoid spinning on an output deadline while waiting for policy. Vblank
retirement opens that tick immediately; cursor-only presentation remains
available between ticks when the scene is current.

`weld-app` re-exports its exact supported Bevy version as `weld_app::bevy` so
plugins can share Weld's ECS, application, and rendering types without an
independent version choice. A plugin may depend directly on that same exact
Bevy release when it needs to enable an additional additive feature, but a
different Bevy version has incompatible types and builds a separate framework
artifact. Until Weld removes its temporary wgpu 30 compatibility patch, an
out-of-tree distribution must also carry the root patch configuration described
below; dependency patches do not propagate from a library crate.

The builder is bootstrap-only. Reloadable window, input, appearance, and other
policy settings belong in ECS resources, where Bevy change detection lets
systems observe replacements without recreating the application or losing
client and window state. A setting backed by live native state must eventually
cross the host boundary as a typed request; backend choice, GPU selection, and
other immutable roots require a deeper reinitialization or process restart.

The one-shot runtime does not yet implement application replacement or crash
recovery, but its ownership boundaries must leave that possible. Smithay and
the live Wayland socket and client connections belong to core rather than to
Bevy policy. Any future replacement flow should snapshot durable policy and
window state with Weld identifiers and project-owned data—not Bevy `Entity`
values or raw Smithay objects—then rehydrate a new application host against
the retained core connection state. Do not partially rebuild those roots as a
side effect of ordinary settings reload.

`weld-app` keeps native host-ingress records behind its public surface facade.
The `test-support` feature exposes those records only so downstream policy
crates can exercise complete lifecycle behavior. The standard desktop distribution
enables that feature consistently across runs, tests and benchmarks to share
compiled dependency artifacts. Plugins consume the ordinary surface facade;
fixtures use the hidden ingress records. Diagnostic presentation requires an
explicit fixture-installed callback on `AppShell`.

Weld owns the outer host, Smithay server, event-loop orchestration, and native
presentation boundary. Bevy supplies its app schedule, renderer, UI primitives,
and BSN scene composition, rendering both client surfaces and shell UI through
Bevy's manual render-device path. The nested adapter presents a Weld-owned
texture through winit. A physical adapter will bind Smithay-owned output
allocations at the same application boundary. Do not enable Bevy's window
runner or expand its features without a concrete need.

Bevy is pinned to 0.20.0 with native wgpu 30 support. Weld uses wgpu's initial
HAL-texture state API for DMA-BUF imports. Two narrowly patched upstream crates
remain: `vendor/bevy-render` preserves manual-target scale and metric change
detection, plus a capability guard for Tracy GPU timestamps; `vendor/bevy-ui`
preserves fractional border insets. Their adjacent `.upstream` records describe
refresh and removal criteria. Both the desktop and standalone Bevy mobile
assembly use these patches.

The compositor shares Fontique's system font cache and keeps one reference to
each font blob used by Bevy's glyph atlases. Bevy 0.20 prunes inactive font
sources after two frames but keys its longer-lived atlases by blob ID. Keeping
that ID stable lets a recreated tab strip reuse the original glyph textures.
Weld follows the fonts selected during shaping, including fallbacks, and
releases its reference when the last atlas for that font disappears.

Weld's retained UI path gates extraction and preparation on scene invalidation.
During shell initialization it replaces Bevy's unconditional `clear_batches`
cleanup with a conditional registration, retaining ordinary-image batches for
content-only replay. Border-underlap extraction starts from computed layout
on each changed node and explicitly invalidates Weld-owned marker/backing-node
changes. Surface clipping supports resolved elliptical corner radii while
keeping exact circular distances for crisp pixel-snapped content.

Weld accepts multiple xdg-toplevels backed by `wl_shm` or linux-dmabuf and
exposes their lifecycle through protocol-neutral ECS entities. The host snapshots
SHM pixels once; `weld-app::shm` uploads directly from that shared snapshot into
a reusable texture per surface layer. Same-size updates retain their image and
binding identities without cloning pixels into Bevy assets. Texture registration
runs after renderer startup; resize, layer removal and destruction retire old
registrations. One SHM texture remains available across DMA-BUF transitions as a
fallback until promotion completes and for reuse if SHM resumes.
A DMA-BUF is imported as an external Vulkan image and
sampled directly by the private material behind `SurfaceNode`; the path has no
CPU pixel copy, GPU normalization blit, or intermediate surface texture.

Smithay publishes a neutral `ClientSurfaceCommit` through its adapter. The
commit shares one immutable `ClientSurfaceState` and its geometry/inventory
vectors using `Rc`; relays and consumers retain the snapshot without copying
those vectors. A changed layer is retained, removed, or a replacement
`ClientBufferLease`. A lease contains adapter-private access and completes only
after its final consumer drops it. Snapshot mutation uses explicit copy-on-write;
admitted consumers can take uniquely owned state without cloning its vectors.

`weld-client::PendingClientEvents` owns pending-state coalescing for the client
runtime and encoded source. Each consumer keeps its own queue
and cadence; encoded queues also separate hoist sessions. Within an ordered
segment, interleaved surfaces retain their latest unobserved commit and carry
forward retained-layer content. Replacing a snapshot drops that consumer's old
references immediately. Controls and mapping transitions preserve order;
metadata coalesces independently within the segment. Retained-buffer merging
allocates no temporary lookup table, and fully replaced inventories need no
snapshot mutation. Bounded queues admit replacements at capacity and reject new
records without modifying existing pending state.

All three presenters consume `ClientPresentationInbox`, which uses the same
ordered-coalescing decisions as `PendingClientEvents`. It preserves lifecycle
barriers and carries unobserved retained-layer buffers forward. Its
`PresentationMailbox` is also the native-image handoff used by Godot and mobile.
The mailbox has inline storage for either the latest snapshot or two snapshots
with jitter smoothing. Smoothing selects immediately, retains a final frame
without requiring another arrival, and skips the older of two frames after
two nominal display intervals (at most 34 ms). Layout/inventory changes retire
queued history; controls collapse preceding history before crossing the barrier.

Desktop local surfaces use latest mode. Relocated surfaces use smoothing before
GPU import, conservatively bounded by the fastest configured output interval;
another policy opportunity is requested while a final snapshot remains queued.
Godot and mobile drain client events on their coordinator thread and apply
smoothing at the owned-image handoff to the display thread. Thus they do not
add a second jitter queue at client-event ingress. Display opportunities remain
owned by each native host, Winit, or OpenXR; the common queue makes no sleep,
GPU, or platform calls. Its counters distinguish selected, capacity-superseded,
stale, and invalidated snapshots, separately from network loss and scanout.
This is bounded selection, not phase-locked playback: a 60 Hz source on a
120 Hz display is not yet explicitly assigned every second display refresh.
The mobile age bound currently follows its requested 60 Hz stream interval.
Native evictions and drains transfer ownership so Android/Godot image release
can run outside queue locks. Godot retains its window inventory, frame-credit
budget and native composition-layer presentation.

At the next presentation opportunity `AppShell` resolves the surviving leases before ECS
ingress and asks the core-owned DMA-BUF manager to resolve a
Wayland or transported external DMA-BUF image into a Bevy handle. Application
plugins receive only retained content, pixels, or a Bevy `Handle<Image>` with
project-owned sampling metadata; they
never handle Smithay protocol objects, file descriptors, Vulkan images, or
wgpu resources. Bevy applies prepared events in admission order. Its pre-role
cache retains prepared images until their surface entity exists; frame
supersession is decided in the neutral queue before image preparation. Encoders
likewise resolve leases and convert opaque wire state only at admission, rather
than mutating every incoming shared commit.

Native hosts distinguish content demand from application updates. Immediately
before a due update or composition, `HostPolicy::prepare_presentation` admits
selected content and reports structural or asset work. Stable imported DMA-BUF
and uploaded SHM content updates the surface registry and commit revision without running the
main application schedule. Mapping, geometry, input-region, role and metadata
changes escalate to policy in the same iteration. CPU image assets supplied
directly to ECS and prepromoted importer images retain full asset processing.
New/resized SHM textures, new/pruned native images and
post-promotion material changes also request that processing. Startup and
structural settling still run paced application updates. Disabling retained
presentation, or declaring a continuously prepared custom scene, keeps full
application updates. The inbox is selected once per opportunity, including an
opportunity that escalates to policy.
Sending a native resize subscribes policy to the client's next admitted commit,
including a same-size commit. That one-shot observation completes window,
floating-anchor and hoist resize settlement; later content returns to the light
presentation path.

Explicit local inactivity also controls desktop content admission. `AppShell`
retains one coalesced snapshot for a hidden surface whose geometry, mapping,
input regions and buffer inventory match its last admitted state. These pixels
do not request a host policy/render opportunity and do not enter unrelated
desktop compositions. Structural/control changes and pending resize
acknowledgements still pass through ordinary admission. Publishing local
visibility moves the latest snapshot back into the presentation inbox and
rearms policy even if the client sends no further commit. The admission state
keeps layout metadata separately from buffer leases and retires both on
destruction. Unknown surfaces remain active until policy explicitly declares
them inactive. Native protocol dispatch and independent remote consumers keep
their existing cadence and callback ownership.

The first deferred replacement detaches any older locally imported DMA-BUF for
that layer and schedules its retirement through the ordinary render/completion
boundary. This bounded cleanup prevents the old displayed lease plus the latest
deferred lease from exhausting a small client buffer pool. Later hidden frames
need no cleanup compositions. Layers without a replacement retain their current
content so a partial update cannot discard an unchanged subsurface.

Completed output frames carry sampled surface/layer identities and their admitted
commit revisions. The renderer verifies current GPU bindings and prepared draw
batches before reporting a sample. Smithay presentation-feedback objects remain
in the core adapter, which transfers matching feedback to native frame retirement.
DRM completes it with page-flip timing; nested presentation supplies software
timing. See [presentation feedback](drm-presentation.md#presentation-feedback).

The local inbox has no effect on protocol processing, device-paced input, or
relay observation in `ClientRuntime`. Other consumers retain their own cadence.
The Smithay adapter still constructs geometry/inventory snapshots per processed
commit; this sharing boundary removes downstream copies, not the initial tree
walk, protocol-state application, or SHM copy.
Each leased DMA-BUF pins its validated GPU import through deferred preparation,
including after destruction of the original protocol buffer. The renderer
checks the import-cache identity before staging that pin; separately allocated
import namespaces cannot alias each other's IDs or native images.

Surface entities describe protocol lifecycle, mapping, geometry, and input
structure. A buffer-only commit updates private surface and render resources;
it does not replace surface components. A resource-owned commit sequence is
kept separately for policies such as completing an anchored resize after the
next client commit. Each surface layer also owns a stable transparent selector
image. Materials keep that selector handle while the private render binding
chooses the currently displayed client image, so rotating a client buffer pool
does not appear as ECS or material identity churn.

`HostBuilder::prepare` opens the wgpu instance, adapter, device, queue, output
extent, composition format, and DMA-BUF resources before Bevy is constructed.
That ordering prevents Bevy from selecting a second device. Preparation yields
a render context and a same-thread, one-shot runtime; the context is consumed
while constructing `AppShell` and is not retained across output resizes. The
resulting `CompositionHost` is a Bevy-free core contract. Each backend owns one
`ClientRuntime` above every registered adapter. It drains neutral events,
routes unconsumed device-paced input without a Bevy tick, applies neutral
requests and ordered adapter commands, advances application policy, and
requests composition into an owned or backend-leased target. The local
Smithay adapter shares reusable same-thread queues with `ServerState`, so
Smithay remains the concrete protocol dispatch state while input and requests
are applied in the same calloop turn. `AppShell` is the standard Bevy
implementation and owns the retained offscreen target, but core does not
require it.

Linux-dmabuf is advertised at protocol version 6 only when the selected Vulkan
adapter exposes a DRM render node, external DMA-BUF memory, foreign queue-family
ownership, and at least one sampleable/importable format-modifier pair. The
first slice accepts one-plane ARGB8888, XRGB8888, ABGR8888, and XBGR8888 with
explicit modifiers and optional `Y_INVERT`; implicit modifiers, multiplane and
YUV formats, HDR formats, interlacing, and cross-GPU transfer are rejected. If
capability discovery fails, Weld omits the global and retains SHM rather than
advertising a path that can silently fall back.

Protocol creation performs the real Vulkan import before acknowledging a
DMA-BUF. Each live `wl_buffer` pins that imported Vulkan image and memory in a
shared source cache until the client destroys the buffer; commits reuse the
same import rather than duplicating its file descriptor and native objects per
frame. Every committed use has its own release identity even when several uses
refer to that shared imported image. The server still groups the legacy
`wl_buffer.release` event by buffer and emits it only after every submitted use
has completed.

When the Vulkan render node supports syncobj eventfd notification, Weld also
advertises `linux-drm-syncobj-v1`. Smithay validates each explicit-sync commit.
The acquire and release points remain core-owned protocol state and never cross
into the application or plugin APIs. Hardware or clients without that protocol
continue through implicit synchronization.

Client implicit fences and explicit acquire points become Smithay commit
blockers registered with calloop. An explicit point uses syncobj eventfd;
otherwise the DMA-BUF's implicit readiness source is retained. Clearing either
blocker reapplies the held commit in the normal host iteration, which drains
the resulting surface changes and composition demand without polling or
waiting for unrelated Wayland traffic.

After readiness, each layer moves through staged, displayed, and retiring
states. Immediately before Bevy renders, Weld promotes the newest referenced
staged buffer, installs its imported texture under the stable GPU-image
identity of that live `wl_buffer` if needed, and submits a raw Vulkan
foreign-queue acquire. All images acquired for one composition share one
command encoder and barrier batch. The buffer stays acquired and unreleased
across every redraw that reuses it. When a replacement or removal reaches the
application surface registry, the old image remains valid through that
RenderApp submission;
only afterward does Weld submit its foreign-queue release. Queue submission
order therefore surrounds every possible Bevy read without modifying Bevy's
renderer. Superseded staged buffers were never sampled and need no ownership
transfer. Replacement, unmap, layer removal, and destruction all request a
composition; shutdown explicitly drains acquired buffers if that composition
cannot run. Vulkan ownership is tracked per imported image rather than per
surface layer: reattaching one `wl_buffer` or displaying it in multiple layers
shares one acquire, and the image is released only when its final displayed use
retires. Each protocol use still completes independently.

Superseding or removing a staged use drops that consumer's lease immediately.
Its import ID remains pinned in `known_sources` until the next composition
has drained queued application snapshots. Repeated supersession of one import
retains one ID; those identity pins carry no client-buffer use. Sampled leases
still follow the displayed, retiring and GPU-completion path above.

An explicit release point follows that individual committed use. A superseded
buffer that was never sampled signals immediately. A sampled use signals only
after the release submission containing its final GPU read completes. If two
commits reuse one imported image, the earlier use may therefore signal while a
later use remains displayed; the later use retains its own unsignaled point.
Destroying the `wl_buffer` resource suppresses only the eventual legacy release
event and does not discard outstanding explicit release points. Rejected
buffers, unsupported DMA-BUF cursor surfaces, and other never-sampled commits
signal immediately so a client cannot be stranded on a point Weld does not
own.

Prepared surface-material bind groups are cached by material, stable imported
image, sampling parameters, and resource generation. The cache retains the
entries for every still-live member of a rotating client buffer pool and
evicts them when the material changes, the selector disappears, or the client
destroys the buffer. Each material's immutable GPU parameter buffer is created
from the same published snapshot as its binding-cache key and shared across
image generations while the parameters remain unchanged. Late image promotion can precede Bevy's material
asset extraction; owning these uniforms keeps image readiness and clipping
parameters consistent on that first render. Promotion is transactional: the
surface registry publishes a pending image only after native acquisition and GPU-image installation both
succeed. Failure retains a compatible previously displayed image, or the
transparent selector when no compatible image exists.

`weld_app::retained_ui` retains extracted UI entities, geometry, ordering and
prepared bindings between scene changes. Each composition checks change ticks
on UI nodes, text spans and cameras, structural counts, relevant asset events,
output metrics and GPU-image registrations. The check runs at composition time;
expired asset events and component removals across intervening policy updates
still invalidate the cache. Bevy's propagation intermediates are filtered in
favor of their final computed components. Native image-registry no-ops preserve
change ticks, and stable surface material handles preserve their component ticks.

Shader asset messages age only when Bevy's render sub-app runs. A physical
page flip can delay extraction across multiple policy updates. The pipeline
cache reads shader additions, changes and removals during extraction, so the
queue must survive those updates and native replay. Invalidating the UI cache
alone cannot restore a missed shader addition.

Scene changes select full extraction and preparation, with a subsequent settling
frame for render assets. Border-color-only changes prepare once: their colors
are extracted directly into vertices and introduce no assets to settle.
Concurrent asset, structural or other component changes preserve settlement.
Stable frames skip UI extraction, queueing, sorting and
bind-group preparation. Surface selectors refresh their bindings immediately
before rendering on every frame. Bevy's normal extraction callback, asset
uploads, device-error handling, output attachment setup, render graph and cleanup
continue to run, surrounded by the same core acquisition/release lifecycle.
The GPU redraws the output using the retained batches, preserving blending,
clipping and stacking. Renderer startup retires cached entities and forces
preparation.

Mesh, sprite, 3D-camera and viewport-node scenes select full preparation.
Custom time/external-state renderers can attach `ContinuousUiPreparation`;
assemblies installing additional rendering pipelines can set
`RetainedUiSettings.enabled` to false. `RetainedUiStats` and the
`weld_render_cache` trace target expose preparation/reuse decisions.

A persistent completion worker waits for release-barrier `SubmissionIndex`
values and wakes calloop. The server thread then signals any explicit timeline
point with a CPU syncobj ioctl and sends `wl_buffer.release` when the buffer's
last use has completed. The GPU wait remains off the compositor thread; there
are no timers, status polling, per-frame threads, or Wayland resources in the
worker. Importing a native Vulkan completion fence directly into the release
point is a possible refinement, not part of the current correctness contract.
The first acquire uses `GENERAL` as the producer-owned layout, following the
Wayland/Vulkan compositor convention for an initialized external image.
Running this path with Vulkan validation layers is a release gate once those
layers are available in the development environment.

Every `PendingWaylandDmabufUse` must either become a lease through
`DmabufContext::lease_dmabuf` or pass through `release_unrendered`. The
`DmabufAccess` moved into the resulting lease contains no Wayland release
identity. `DmabufManager` instead keys GPU consumption by the lease's neutral
`ClientBufferUseId`, allowing local Wayland and transported leases to share the
same renderer-completion path. The pending Wayland use does not yet have a
`Drop` fallback, so a future core-internal hardening pass may replace its
release duty with an RAII completion token. Violating this invariant retains
an explicit release point and its timeline import device, not only the legacy
buffer release.

`weld_app::pixel_snap::PixelSnap` aligns a UI subtree's final physical origin
after layout and before clipping. Ancestors retain continuous geometry, so
decorations and rounded content boundaries move smoothly. Descendant rendering
and input regions inherit the same adjustment. Surface mounts require this
marker and use unrounded layout; when an integral source crop differs from its
physical layout size by at most one pixel, the surface presenter supplies its
native texel extent. Authored scaling and fractional crops retain their sampling
ratio. Rotated, sheared and reflected nodes retain their authored transform.
A Vulkan checkerboard regression verifies texel-exact content inside a smooth
fractional-scale frame, alongside subtree, marker-removal and input-transform
tests.

`weld_app::border::BorderUnderlap` extends existing solid border paint inward by
one physical pixel. Its backing-node reference places that same border draw above
the frame background and below client content, covering the antialiased join as
the frame moves through fractional positions. Layout, surface sampling and input
geometry retain their original dimensions. SSD and group frames share this path;
configured edge colours and split highlights remain owned by `BorderColor`.
A GPU regression checks all four edges at fractional positions, unchanged layout,
and client content painting above the overlap.

Wayland ARGB channels are premultiplied in their encoded representation while
Bevy UI blends straight alpha. The surface material loads source texels from
the imported non-sRGB view, unpremultiplies encoded RGB (or forces alpha for X
formats), converts sRGB to linear, and returns straight alpha directly into
Bevy composition. Pixel-aligned 1:1 presentation uses one texel load within a
small alignment tolerance. Scaling, rotation, or subpixel placement loads four
neighboring texels, normalizes each independently, and interpolates in linear
space. Taps clamp to the complete client texture rather than a viewport crop,
matching Bevy's former image sampling. This makes a scaled translucent sample
more expensive than a normal Bevy image sample, but removes the full-surface
read, write, and later reread previously performed for every client commit.
The material's whole-buffer `Y_INVERT` and viewport-coordinate mapping execute
in WGSL and are covered by runtime visual validation. Duplicating that
coordinate expression in Rust would not verify the shader; a shader execution
or image-comparison harness is the appropriate automated coverage when Weld
adds one.

Readable subsurfaces above the toplevel root are ordered and positioned as
internal Bevy image layers behind the same project-owned `SurfaceNode`; the
root image stays on that node so its rounded clipping and root-only fast path
remain intact. On first map, `weld-window` admits each client toplevel into a
distinct `ManagedWindow` and relates the short-lived surface entity as its
occupant. Presenters claim the managed window independently, so client content
composes with ordinary Bevy UI without making presentation-root identity or
surface lifetime authoritative for window policy. Smithay remains responsible
for Wayland protocol state and applies focus or close actions chosen by ECS
policy; it does not own window placement, stacking, or decoration. The nested
final wgpu pass presents or captures Bevy's completed texture. The application
keeps a stable manual texture-view handle so a future physical adapter can
substitute a Smithay-leased output allocation without retargeting cameras, UI,
picking, or plugins. An owned target remains necessary for capture, offscreen
composition, composed-desktop streaming, and composition while a physical
session is inactive. Presentation-free application hosting needs no such target.
The removed DRM presenter is not a fallback. The DRM host substitutes a
Smithay-leased view while active and the same output's owned view while
inactive or capturing. Detailed follow-up sequencing is tracked in the
[DRM output adapter plan](drm-rendering-improvement-plan.md).

Demand-driven composition and client frame callbacks remain independent of
physical output availability. Startup, first client mapping, and structural
shell changes use a bounded settling sequence because Bevy main-world, layout,
extraction, asset preparation, and render work need not converge in one pass.
Ordinary client commits request one composition and do not turn Weld into a
continuous renderer.

`weld-client` owns bounded client cursor feedback: named shapes from the
standalone `cursor-icon` crate, hidden state, and validated straight-alpha RGBA
images with hotspots. Feedback is separate from surface commits and is selected
by `ClientRuntime`'s current pointer route/capture, including loopback aliases;
keyboard focus never selects a cursor. Unmap, destruction, and retired aliases
cannot leave feedback authoritative for an absent route.

`weld-core` owns backend-neutral cursor configuration, Smithay cursor-surface
lifecycle, and native raster normalization. Cursor callbacks only mark state
dirty; ownership is resolved after Smithay dispatch returns, outside its pointer
mutex. `weld-app` exposes reloadable
`CursorSettings`, interprets Bevy's standard `CursorIcon`, and accepts transient
`CursorRequest` overrides. Nested mode delegates final cursor presentation to
the host window system and supports custom Winit cursors. DRM mode normalizes
named and client cursor images into per-output Smithay `MemoryRenderBuffer`
elements. The global pointer is
projected into each output's local coordinates, so a cursor visual intersecting
a seam can be considered on both outputs. Smithay chooses each GBM cursor
plane; the existing composition blitter supplies the GPU fallback. Cursor-only
motion does not dirty the Bevy scene.

All hoist bindings carry cursor feedback over control, independently of codec
work. One cursor update may be outstanding per connection; subsequent updates
retain the newest desired image per surface until `CursorReceived` acknowledges
receipt, not display. Identical state is suppressed. Withdrawal does not free the
slot prematurely: the receiver acknowledges late feedback without resurrecting
the withdrawn surface. A missing acknowledgement stalls only cursor feedback,
with one warning after two seconds on the next ordinary relay poll.

The receiver retains the latest cursor preference across unmap/remap, but only
a currently mapped surface under the pointer has cursor authority. Newer cursor
control can overtake video-delayed mapping commits; erasing preference on unmap
would lose that update while source deduplication suppresses its resend.
Destruction and withdrawal still discard it. The source conservatively clears
its own remembered/sent cursor on observed unmap so a later enter can publish a
fresh default.

Bitmap cursors use destination-controlled scale-to-fit sizing: the larger
dimension equals configured nominal size times output scale, preserving aspect
and hotspot even when that requires upscaling a small sprite. This is shared by
local and hoisted cursors; clients choose artwork, not displayed nominal size.
The canonical source raster is at most 128x128 (64 KiB), with crop/viewport
normalization and no unconditional source upscaling. Native destination rasters
are bounded at 512 pixels per dimension. Explicit `CursorRequest` overrides
take priority, with the override flag change-tracked independently of the icon
so ending a resize restores client authority even when its hover icon matches.
DRM cursor selection runs outside the Bevy frame gate. See
[Cursor feedback](cursor-feedback.md) for validation and limitations.

Raw input is forwarded to the focused client in order and retained for the next
refresh-paced application update. Explicit keyboard repeats bypass the physical
input projection buffer; see [Keyboard repeats](keyboard-repeat.md) for stable
cadence ownership and the reloadable legacy fallback. This contract lets client
delivery run at device-event pace without running Bevy schedules at the device
polling rate.
The standalone libinput adapter preserves accelerated and unaccelerated motion,
scroll phases, gestures, clickfinger policy, and timestamps as protocol-neutral
events. The DRM host connects it to Smithay's session and seat lifecycle while
the output compositor remains authoritative for KMS presentation.
Bevy remains authoritative for root/layer selection and shell interaction.
Smithay re-evaluates the selected surface tree's current input regions and
subsurface ordering for every raw pointer event. Crossing an application-owned
clip boundary or moving between Bevy layers becomes authoritative on the next
composition frame; motion within the published client layer uses the retained
affine mapping at raw input pace. A held pointer button suppresses
frame-published pointer-focus replacement; Smithay grabs themselves remain
authoritative over event delivery. Bevy pointer projection stays in the press
output's coordinate space while any button remains held so generic drag deltas
stay continuous across render targets. The final release is delivered in that
captured space, then the unchanged pointer position is immediately republished
on its current output so stationary picking does not retain the old target.

Native pointer constraints (`zwp_pointer_constraints_v1`) belong to the
application-visible seat. A focused, mapped, locally visible surface can lock
the pointer or confine it to the intersection of its committed constraint and
input regions. The DRM host corrects desktop motion before application hit
testing and rebases libinput's position; device-relative deltas remain unchanged.
Locked delivery suppresses absolute `wl_pointer.motion` while preserving relative
motion, buttons and scrolling. Confinement clips the motion path through the
region, including holes, and respects the published affine client mapping.
Keyboard focus loss, local hiding, unmapping, controller retirement and host
focus loss release constraints. Persistent constraints can reactivate when
eligible; one-shot constraints cannot. A committed unlock-position hint is
applied only while its client still owns the current local pointer route.

Remote constraints remain scoped to their controller's application seat and
cannot capture the physical desktop pointer. Nested validation forwards local
locks to the parent Winit window and uses raw device motion while locked. A
parent that rejects locking causes local constraints to be disabled for that
nested session. Nested surface-region confinement is declined because Winit's
Wayland backend cannot mirror an arbitrary child region to the parent cursor.
Physical DRM supports both operations. Cursor hiding remains client-controlled
and independent of pointer locking; see [Client cursor feedback](cursor-feedback.md).

The libinput adapter preserves each device's default acceleration profile and
speed, configures supported tap and clickfinger behavior, and retains swipe,
pinch, hold, scroll, cancellation, and timestamps in backend-neutral events.
The eventual input-settings API must preserve global, device-type, and
device-specific locality. Nested mode continues to use motion transformed by
the parent compositor, and Winit does not expose the parent Wayland gesture
stream.

Weld advertises `xdg-decoration` and configures its decoration objects in
server-side mode. The legacy KDE server-decoration manager also advertises
server-side mode by default so GTK 3 can omit its default titlebar. Weld honors
explicit KDE client-side and undecorated requests, including those made before
the XDG toplevel exists. Surfaces without a decoration object keep client-side
ownership. A late
decoration decision swaps the client- or server-decoration presentation while
the durable `ManagedWindow`, desired geometry, stacking, focus, occupant, and
backing assets remain intact. Presentation insets adjust outer desired geometry
by their delta, preserving desired client content size without configuring a
client solely because chrome changed. The presentation root's entity identity
is intentionally not stable.

`ClientSurfaceCommit::alpha_mode` separately records whether a media adapter
discarded the original tree's transparency. Ordinary Wayland commits preserve
alpha semantics, even for naturally opaque buffers. The opaque encoded source
declares `Discarded` before scheduling every commit, including retained-buffer
updates; native and loopback relays preserve that declaration. The encoded
destination rejects commits that do not declare the selected opaque mode.
`ClientBufferMetadata::opaque` and `MappedSurface::opaque` instead describe
pixel sampling and do not select a frame policy. The unreleased wire protocol
uses development revision 1; both endpoints must run matching builds. That
number alone is not a compatibility guarantee across development snapshots.

Encoded commits have no application ACK or per-surface stop-and-wait gate.
One encode batch runs at a time. Local media headroom admits the next batch;
pressure coalesces unencoded commits while ordered control and completed media
remain independently bounded. Transport write completion wakes static sources.
The receiver independently budgets control references and compressed bytes.
Its stream-affine decoder pool grows on actual work, up to four workers and
eight outstanding jobs (two per worker), with sixteen decoder generations shared
across the pool. Interaction-weighted group turns admit front commits and at most
one compatible successor per surface; age-based service prevents permanent
background starvation at available admission opportunities. Focus alone has
less weight than active input. See [interaction scheduling](interaction-scheduling.md)
for policy, ordering, and per-port scope. Workers submit available packets before waiting on older
frames; FFmpeg reserves extra frame slots for the explicit pipeline depth. Each
commit still applies atomically in FIFO order. Retirement protects
inventory, pending media, undecoded references and active jobs. Converted XRGB
output owns separate storage and does not keep an obsolete codec context alive.
Reservations remain charged until the worker acknowledges retirement.
See [receiver decoder pooling](receiver-decoder-pool.md) for lifecycle and limits.
Withdrawal preserves already-published media to resolve
late cancelled references. Native buffer release and cursor ACKs are unchanged.
See [ACK-free streaming](ack-free-streaming-plan.md) for bounds and limitations.

The default UI policy presents alpha-discarded toplevels with destination SSD
and a `WindowGeometry` content mount, retaining the source client's decoration
declaration. Cropping removes the client's shadow and invisible resize margins;
SSD restores resize and close affordances with a local frame and shadow.
In-geometry CSD controls, including Firefox's tab strip, remain visible beneath
the additional SSD header. Existing inset reconciliation preserves desired
client content size when the frame changes. Unmapping hides and retains the
existing frame; the next mapped commit resolves the current frame policy without
guessing during the gap. Cropping currently occurs during presentation; encoding
still carries the whole buffer. Pre-encode cropping requires a separate mapping
change because committed geometry can change even when buffer extent does not.

`WindowPresentationOverride` lets an optional presenter reserve one managed
window without teaching the default CSD or SSD plugins about that feature.
Those presenters revoke and suppress all of their primary, secondary, and
popup projections while an override is present. The owner may supply an
ordinary `PresentsWindow` tree or deliberately keep the window locally
unpresented while preserving its applied inset and outer-geometry contract.

Ordinary client policy follows direct `OccupiesWindow` relationships only.
`WindowClientResolver` consistently uses that occupant for presentation,
focus, configure/resize, close, output membership, preferred scale, and
protocol move/resize. `WindowAdmissionHold` lets another policy temporarily
keep a mapped client out of default admission without inventing a proxy
occupant or transport-specific branch in the window primitive.

`weld-hoist-core` implements the current same-process loopback as a real
`weld-client` adapter. The adapter observes local source events, retains their
current atomic role and commit state, and republishes selected surfaces under
an independent Relocated source namespace. Buffer replacements reuse the
upstream lease's erased access payload; completing the destination lease drops
one upstream consumer. The destination relay rewrites input, focus, close, resize
and output requests back to the source surface, preserving the loopback client's
independent seat. Owner-related
popups are mapped automatically. Relay-generated events are published in the
same runtime drain but are not recursively observed, preventing relay cycles.

`HoistEndpointRegistry` is application orchestration, not a wire or transport
contract. Its monotonically allocated `HoistEndpointId` identifies one
registered endpoint only within the current Weld process; it is distinct from
a device identity, peer connection, presentation target, transport kind, and
`ClientSourceId`. The default endpoint is consulted only when starting a new
hoist family. Every resulting session stores that endpoint ID, so later family
members, reclaim, unmap, and failure recovery keep using the owning endpoint
even if the default changes. Active endpoints must allocate non-overlapping
destination `ClientSurfaceId` namespaces.

Registry entries remain present while sessions can reference them. A lost
connection is represented by `HoistEndpoint::is_available`, making the entry a
stable tombstone rather than allowing its ID to be reused for another peer.
The standard distribution registers a startup endpoint for source/loopback use
and dynamically registers approved phone connections. Explicit `HoistWindow`
targets preserve the desktop default endpoint. Disconnected non-default entries
retire after the last referencing session; endpoint IDs are never reused.
Destination-only startup installs neither the registry nor `weld-hoist`.

`weld-control` owns same-user CLI approval, private persistent trust and the local
control socket. Its native launch RPC delegates to a bounded `weld-core`
launch channel. The shared native loop services requests outside Bevy's frame
gate and uses the existing child owner for display/cursor/session environment,
process creation and reaping. Each request carries exact arguments and an
absolute working directory; replies report process creation or spawn failure.
Local launch is also installed for headless and destination-only assemblies.
See [Native application launch](native-launch.md) for commands and validation.
`weld-control::windows` serves owned managed-window snapshots published after
the domain inspection collectors. A coalesced revision supports bounded async
waits without holding the compositor or the serialized pairing/launch handler.
`server-less` generates native JSON-RPC dispatch and the socket client's CLI/MCP
interfaces. Schemars supplies field-level wire schemas; the official MCP SDK
owns the stdio lifecycle in `weldctl mcp`. See
[Native window inspection](native-window-control.md) for commands and validation.
`weld-hoist-iroh::pairing` supplies authenticated connections and enrollment /
application control streams to `weld-hoist-core::session` drivers. Core owns
catalogue subscriptions and command dispatch. weldwm translates approved
requests into ordinary hoist/reclaim messages. The runtime-owned desktop relay
forks cached source snapshots per connection, sharing upstream buffer leases and
the existing encoded source pipeline. A separate coalesced policy wake services
catalog/selection changes without putting media or pointer traffic through Bevy.
See [Phone pairing](device-pairing.md) for approval semantics and current limits.

`Super+H` asks `weld-hoist` to detach and admission-hold every mapped toplevel
from the focused surface's stable `ClientId`. That identity represents one
adapter-namespaced Wayland client connection; it is not a process ID, app ID,
window class, or title. Same-client affinity covers independent application
windows that omit `xdg_toplevel.set_parent`, while explicit parent metadata
still describes the stronger toplevel-family relationship. Members already
present keep their durable source windows as hoist-owned Reclaim placeholders;
later same-client toplevels admitted through automatic following have no
source slot to preserve, while a direct request preserves the requesting
window's existing slot. The relocated toplevel enters `weld-window` through
ordinary admission and occupies an independent managed window. It therefore
uses normal CSD or SSD, focus, scaling, output membership, resize, CSD
interactions, and popup presentation. SSD's red hoist styling follows generic
Relocated provenance, not a hoist-specific window flag.

Loopback reclaim hides and configures the relocated receiver to the preserved
slot's client size, waits for settlement or a bounded recovery deadline, then
emits an ordered adapter `Unmap` command. The original client is reattached
only after the relocated surface's Destroyed event has removed the receiver.
Remote close leaves a preserved slot as a dismissible closed tombstone.
The loopback adapter remains useful as an in-process contract test. A separate
`weld-hoist-local` adapter now carries the same client lifecycle between two
sibling Weld processes. It does not turn the loopback representation into a
wire contract or add a media codec, network transport, pairing, or discovery.

The local binding uses Postcard records over an authenticated same-UID Unix
`SOCK_SEQPACKET` connection. `SCM_RIGHTS` attaches DMA-BUF plane descriptors to
the atomic commit that names them. The first use binds one allocation; later
uses refer to its stable buffer identity without duplicating descriptors or
reimporting the Vulkan image. Native `wl_buffer` destruction and final session
unmap send explicit retirement, while committed-use leases independently
return only after destination GPU consumption. This DMA-BUF path does not copy
pixels. A client that submits SHM instead uses a separate, explicit
compatibility path: core's already-normalized packed BGRA pixels are copied
into a sealed anonymous file, its descriptor crosses in the same commit, and
the destination validates and copies those pixels into its ordinary SHM lease.
SHM allocations are neither advertised as DMA-BUF nor entered into the
bind-once DMA-BUF cache. The send queue bounds descriptor ownership so a
stalled peer cannot retain an unbounded number of per-commit SHM files.

Encoded Unix sources, connected Iroh sources and pending Iroh sources all use
`EncodedSourcePort::configured` with the same transport-neutral options. Budget
attachment, access-unit dump setup and disconnect-on-configuration-failure live
in `weld-hoist-encoded`. Unix and Iroh native assemblies use
`native::registration::SourceRegistrationOptions` and the same backend/wake
constructors. The manual policy endpoint receives the destination namespace.
The pending wrapper owns authorization readiness only. Presentation claims are
separate from source construction: the source relay claims each mapped root,
and receiver output preferences supply its cadence. `ClientRuntime` validates
the claimant's declared upstream and routes its identity to the owning local
adapter. The Wayland bridge applies the claim in `ServerState`, where each
rate-less claim can be resolved against the root's preferred output before
choosing the fastest active consumer. `weld-window::activity` separately publishes
changed local demand through `SetPresentation`, including paused demand for hidden
or locally unpresented clients and inherited demand for their popups. Presentation
requests stay with the addressed viewer instead of following input aliases;
loopback forwards its claim updates before native staging. Active adapter demand
bypasses the native callback ledger and aggregates explicit local demand, so a
local display cannot delay its draw opportunities. With only local demand active,
callbacks return to native presentation. With no active demand, callbacks remain
pending. Transitions withdraw already-staged callbacks or restore and wake native
presentation without needing a new commit. Implicit native behavior remains the
fallback for hosts without window policy. Manual commands
route claims before native staging, and automatic admission routes them after
ordinary ingress. Local roots receive their next draw opportunity after native
submission succeeds. DRM scanout admission still waits for the matching CRTC
vblank; GPU buffer-use leases follow their own completion.

The mental model is moving a window between monitors: size, scale and cadence
follow the presenter. Foreign output IDs do not become local native outputs.
No per-frame acknowledgement is added, and callback completion never releases
a GPU lease. This boundary correction alone does not diagnose the observed
headless latency or AV1 VCN resets.

Destination requests and already-addressed input re-enter `ClientRuntime`
immediately after transport ingress, outside Bevy's paced frame gate. Foreign
output IDs never reach the source. Instead, destination output membership
publishes a fractional `scale_120` preference that temporarily overrides the
source surface tree's preferred scale while leaving its real output
enter/leave state unchanged. Reclaim configures the authoritative source
surface to its preserved placeholder size and waits for a newer source commit.
Peer loss synthesizes exact releases for remotely held keys, buttons, gestures,
and finger scrolling before restoring source presentation.

The first supported topology is two sibling compositor processes. A source
blocks for one startup peer and a destination connects before either runtime
starts; dynamic admission and reconnect are not implemented. The Unix binding
uses a same-UID local socket. The encoded Iroh binding uses an authenticated,
encrypted connection reached through a trusted source ticket and checks the
destination's authenticated EndpointId against an explicitly supplied identity.
The binding owns private one-shot rendezvous files and bounded concurrent
bootstrap; neither enters the semantic hoist protocol. This is transport-peer
approval, not device pairing or mesh authorization. Nesting the
destination as a client of the source is deliberately unsupported because it
would create an input/focus feedback path. See [Local hoisting](local-hoisting.md)
and [Iroh hoisting](iroh-hoisting.md) for commands, validation, and current
constraints.

Core translates Smithay's `xdg_toplevel.set_parent` state into stable
`SurfaceId` parent metadata; no Wayland object crosses into the application
model. `WindowFamilyResolver` follows direct authoritative occupants through
that metadata. The local hoist plugin groups one source/destination session
per independent toplevel under one same-client family ID and reclaims every
admitted toplevel in that group atomically. Members present when hoisting
begins retain their source layout slots and receive individual Reclaim
placeholders. Members first admitted through automatic following while the
client group is already active are receiver-only because they never occupied
pre-hoist source layout. Reclaiming or unmapping members temporarily block
further admission for that client. Closed tombstones retain their original
layout slots but do not block admission or keep a client group active. Persistent
source windows instead release the hoist override and return to a matchable
vacant slot when their client closes. A newly
opened same-client replacement may therefore be followed without adopting or
removing the old tombstone's slot. If no live session remains, a direct request
may start a fresh family while old tombstones remain independently dismissible.
If another member keeps the group active, locally opened windows are followed
after transition blocking settles, except members explicitly detached from
that family by reparenting, protocol unmap, or receiver loss; ending the final
member ends the group instead. A direct `Super+H` request opts a detached member
back into an unblocked active group while preserving its local slot. A later
family may also admit it normally because detach state is scoped to one
`HoistFamilyId`. Destroying a captured member remotely keeps its slot as a
dismissible closed tombstone without a Reclaim action; ordinary protocol unmap
instead ends that member session so a later remap can return through default
presentation. Popups and subsurfaces remain within their owning surface tree.
An independent same-client peer that later joins the declared parent tree is
promoted to an explicit family member. If that member is subsequently
re-parented out, it alone is unmapped from the destination and restored
locally and remains detached from automatic following for the lifetime of that
family; the remaining client group stays hoisted. SSD uses focused and
unfocused red border shades from generic Relocated provenance without querying
hoist-owned state.

Enabling Smithay's `desktop` feature for focused protocol utilities does not
make its `Window` or `Space` types authoritative for ordinary application
windows; their placement, stacking, presentation, and picking remain ECS-owned.
`wlr-layer-shell` uses Smithay's per-output `LayerMap` for anchors, margins,
exclusive zones and configure state. Core publishes a distinct neutral layer
role and an output-local work area. `weld-app::layer_shell` presents those roles
through the shared `SurfaceNode`, including their owned XDG popups, and arbitrates
temporary keyboard focus over the selected managed window. `weld-tile` consumes
`OutputWorkArea` without changing output mode or logical geometry. Layer roots
and their popups remain outside window/hoist admission; complete desktop capture
includes their composition. See [Desktop layer surfaces](layer-shell.md).

Optional rootless XWayland feeds this same native client adapter. Its XWM maps
X11 windows onto associated Wayland surfaces; native `WindowSurface` controls
translate close/resize/activation while shared surface trees own commits,
buffer lifetimes and presentation callbacks. Sampling accepts the native
window geometry as input, covering XDG geometry and X11 frame extents. X11
keyboard targets retain Smithay's input-model handling. Client family IDs use
XRes-reported process identity with conservative per-window fallback, rather
than conflating all windows on the XWayland connection. The single host loop
dispatches compositor state directly, with backend notifications retained in a
same-thread queue for native drivers. See [Rootless XWayland](xwayland.md) for
launching, validation and remaining compatibility work.

weldwm also installs `WorkspaceProtocolPlugin` from `weld-window`. It projects
workspace names, session IDs, visibility and output membership into a neutral
`weld-app` inventory, consumed by the core `ext-workspace-v1` adapter. Protocol
activation requests wait for manager commit and cross back as stable workspace
IDs; the WM plugin resolves entities and i3 policy performs ordinary workspace
switching. Inventory updates follow the complete policy frame and skip unchanged
state. Desktop clients receive one group per output and activation capability.
weldwm's config plugin queues startup `exec` and reload `exec_always` commands
through the existing host client launcher after validated configuration install.

Validated pointer `xdg_toplevel.move` and `xdg_toplevel.resize` requests cross
the Smithay boundary as protocol-neutral ECS messages. The shared pointer
adapter resolves their occupant and offers the operation to the active manager,
which validates ownership and geometry before accepting it. The shared adapter
records protocol-controlled lifetime separately from
pointer-controlled lifetime; Smithay's release-derived protocol end is the
only input fact that terminates a protocol-controlled session.

Presentation crates do not choose window actions. `weld-window` defines
passive `WindowMoveHandle`, `WindowResizeHandle`, and `WindowCloseHandle`
components. SSD and other presentations place those headless affordances on
their Bevy entities. `WindowPointerPlugin` binds primary press to activation,
move handles and resize handles, and primary click to close handles. The active
manager validates ownership and supported geometry before accepting the request.
This follows Bevy's headless-widget and styled-presentation split without
depending on Feathers. `weld-window-ui` retains presentation feedback such as
resize cursor icons, but it emits no move, resize, focus, or close policy.

After accepting an interaction, a manager uses the neutral
`WindowCommand::BeginInteraction` and `WindowCommand::EndInteraction` commands
to publish the single queryable `WindowInteractionSession`. Begin commands are
manager-private by convention; the window primitive validates occupant state
and maintains exclusivity. The shared `weld-window::pointer` adapter
owns the selected input controller, translates frame-paced mouse motion into
the public manager intents `MoveBy` and `ResizeBy`, and ends pointer-controlled
sessions on the button it selected. Those intents are not mouse-specific:
keyboard, touch, gamepad, remote, and scripted systems can provide deltas to
the owning manager through the same boundary. Output re-homing, projection
replacement, and temporary occupant unmapping therefore cannot interrupt an
active floating interaction. Tiled resize sessions retire when their split tree
changes or their workspace becomes hidden.

`WindowPointerPlugin` installs chords from live `WindowPointerSettings`; weldwm's
`floating_modifier` translation provides the modifier, with left-button move and
right-button resize. No modifier chords are installed when the setting is absent. Raw
ingress is the sole chord evaluator: it consumes a matching press and paired
release before client delivery, then retains the frontmost picked Bevy entity
and compositor-logical press position in `PointerShortcutPressed` for the next
application frame. The shared adapter resolves that entity through its
`WindowProjection`, activates an owned window, and starts the selected action.
Modifier resize follows Sway's quadrant rule, choosing one horizontal and one
vertical edge relative to the window's global center. The initiating button is
the pointer adapter's input state. Float policy changes freeform geometry; tile
policy changes adjacent split weights using the same capture and release path.

Captured motion remains in the Bevy input batch but is withheld before Smithay
sees it; this is a narrow shortcut filter, not yet a native shell pointer grab,
and the next forwarded positioned event resynchronizes Smithay's seat
position. A client already holding another button may defer that
resynchronization until its grab ends. This applies to pickable descendants
such as client input nodes and SSD chrome; ignored roots, client-excluded input
regions, and CSD shadow overflow do not become shortcut targets. A consumed
shortcut over background, an overlay, or a window owned by another manager is
a shell-owned dead click and is not replayed to a client. The picked entity is
process-local application state and never crosses into Smithay or `weld-core`.
Equivalent touch interaction remains future work. Smithay owns protocol grab
validation, configure state, and enforcement of the client's committed size
constraints. Repeated
interactive-resize sizes are latest-value coalesced at the Smithay server
boundary and configured at most once per composition tick; pointer motion,
buttons, axes, gestures, and keyboard input reach clients without that pacing.
Physical output traversal changes only the compositor's absolute pointer
position. Relative-pointer delivery preserves the original libinput accelerated
and unaccelerated deltas and microsecond timestamps through the shared input
and hoist paths. Smithay sends position and relative motion within one pointer
frame. Motion coalescing sums relative deltas while retaining the latest
position and timestamp; absolute-only samples form a coalescing barrier.
The nested Winit adapter pairs available raw device deltas with logical window
displacement. When no paired raw event is available it uses that displacement
for both delta fields; Winit timestamps have millisecond precision. Pointer
locking and confinement remain separate work. Hoist peers must be rebuilt
together after the input wire-shape change.
Click activation is observed on the next application frame, after Smithay may
already have established the ordinary implicit click grab. Core records the
positive owner of that ordinary grab so the matching activation may apply
immediately. An ordinary click on shell chrome has no client owner and permits
ECS policy to activate any concrete toplevel during that grab; clear-focus
still waits. Popup and protocol move/resize grabs clear the exception and keep
their normal grab authority. Ending a resize can fold its latched final size
and the cleared `Resizing` state into one final configure. Destruction and close
requests discard any latched size. Fullscreen size and state replace the same
coalesced configure, clearing interactive-resize state together; future maximize
policy must preserve this atomicity. The window domain records the
surface commit revision at each client resize request. For left and top edges,
`weld-float` retains the fixed edge in a private settlement anchor when the shared
adapter ends the live interaction. That anchor remains until the revision
advances, regardless of whether a constrained client commits the exact
requested size, and is discarded if its occupant unmaps. Client-issued
protocol move and resize requests
are accepted only for client-decorated windows; Weld's chrome owns movement
for server-decorated windows. SSD resize handles use the shared pointer adapter.
Client-decorated applications also own the threshold for deciding that a press
has become a titlebar drag. Before the client sends `xdg_toplevel.move`, Weld
cannot distinguish that intent from clicking any other client-owned control.
Weld therefore neither predicts the move nor replays the pre-request distance;
this matches the observed Sway behavior and avoids snapping when the grab
begins.
Smithay does not currently expose a decoration-object destroy callback through
this handler API, so a toplevel remains server decorated after creating that
object until the toplevel itself is destroyed.

Committed `xdg_surface.set_window_geometry` defines the plugin-facing
`MappedSurface.logical_size` and the shell's placement and resize anchor. A
client-decorated presentation renders the full root surface, including visual
overflow outside that geometry. If such overflow exists, Weld treats it as a
client-owned shadow or similar flare and suppresses its fallback shadow; a CSD
surface without overflow receives the fallback. A server-decorated
presentation crops the client to its window geometry and uses Weld's frame and
shadow. Changing decoration ownership therefore changes the presentation's
visual origin without changing its durable geometry anchor.

XDG popups use Smithay's `PopupManager` for protocol trees, committed
positioner state, and explicit seat grabs, while each mapped popup has a
separate protocol-neutral `ClientPopup` ECS role. Popup presentation reuses the
ordinary full client-surface tree, input regions, scaling, and client-owned
visual overflow beneath its owning window presentation. The parent presenter
publishes its client window-geometry anchor, so popup code does not depend on a
particular decoration implementation. Popups never receive `ManagedWindow`,
`WindowGeometry`, shell decorations, fallback shadows, or interactive
move/resize policy. The initial popup slice honors committed client positioner
geometry directly; output-edge flip, slide, and resize constraints remain a
bounded follow-up using the owner's on-output client geometry.

The shared hoist relay forwards every mapped popup role update, including
position and stack changes, and replays pending popup roles when their owner
mapping arrives. Popups remain independently streamed children of the outer
window presentation, outside its content clip. Alpha-preserving popups show
their complete surface at the owner anchor plus popup position and visual
offset. Alpha-discarded popups instead mount `WindowGeometry` at the owner
anchor plus popup position, clipping only their own mount through Bevy's UI
overflow and picking. Mount view and clipping update in place when alpha mode
changes. Input retains the original surface-local coordinates through the
existing `SurfaceNode` geometry origin mapping.

Explicit Wayland input regions are evaluated in protocol order and may extend
outside the window geometry, which keeps client-side resize gutters reachable.
For an undeclared root input region, Weld deliberately treats only the window
geometry as interactive even when CSD overflow is visible; this differs from
the protocol's full-surface default so transparent shadow margins remain inert.
Subsurfaces without an explicit input region use their full logical extent.
Picking targets identify the exact root or subsurface layer, and Smithay
revalidates that target before delivering input to the corresponding live
`wl_surface`. Geometry spanning subsurfaces outside the root buffer is not yet
represented. The private surface material is a project-owned presentation
detail, not the plugin-facing surface contract. Below-root subsurface ordering, role-only
subsurface detachment without a later tree commit, damage-aware uploads,
presentation timing, VRR, and HDR remain explicit spike boundaries rather
than settled compositor architecture.

Nested wheel input stays discrete, while Winit pixel scrolling is treated as a
finger gesture and retains its start, move, end, cancellation, and per-axis
stop lifecycle through Bevy projection and Wayland delivery. Axis frames use
Smithay's existing pointer focus rather than performing another hit test or
changing focus; focus changes remain the responsibility of pointer motion and
button events. Leaving the host window or losing host focus cancels any active
finger axes before clearing pointer state.

Ordinary rendering is event driven. Host and client-surface changes request a
composition directly; Bevy systems that drive continuous visual changes should
emit `bevy::window::RequestRedraw` while they remain active. An output refresh
rate is the upper presentation opportunity for a continuous stream, not a
requirement that every visible client submit a new buffer each refresh. Idle,
slow, or occluded clients reuse or retain their current buffer. Different
outputs, VRR, exclusive scanout, and headless or streaming consumers may expose
different cadences. Bevy primitives participate normally in a requested
composition, but their mutation is not a universal automatic invalidation
signal.

BSN and Bevy's UI work are references for composition, behavior, accessibility,
and state synchronization. Do not add Feathers by default. If Weld adopts Bevy
scene or headless-widget infrastructure, keep domain state authoritative
outside widgets and translate widget events into project-owned actions. We will
design a Weld-specific visual layer separately when a concrete UI slice exists.

Keep provisional decisions easy to reverse. Before making an architectural
change, describe the ownership, boundary, and semantics it establishes. Judge
pre-stable changes by whether they leave a coherent structure, not by diff
size. Prefer smaller incremental changes after the structure and compatibility
expectations have stabilized.

## Native Dioxus client

Build and launch Weld Station from the development shell:

```sh
uv run run-connect
uv run run-connect --android --serial DEVICE_SERIAL
# Package without launching, or relaunch an existing build:
uv run run-connect --android --build-only
uv run run-connect --android --no-build --serial DEVICE_SERIAL
# Opt-in checks with the same environment, profile and default features:
uv run run-connect --test
uv run run-connect --clippy
uv run run-connect --android --check
```

The launcher uses eight build jobs by default (`--jobs` overrides), packages CSS
modules through the pinned Dioxus asset tool, and shares the probe's optimized
Cargo cache under `target/dioxus-texture-probe/cargo`. Output lives in
`target/connect`. Android builds use cargo-ndk, FFmpeg and Gradle from the existing
development setup. The launch path performs builds and packaging; checks run
separately. The shared AnyRender patch in `vendor/anyrender-vello-hybrid` supplies
Linux display initialization and nonblocking GPU completion polling.

The Android package is `org.weld.connect`, displayed as Weld Station. Its signing
key lives in the ignored `apps/weld-connect/.local` directory. Reinstalling with
the same key retains pairing. Android client state lives in the app's private
`files/connect` directory; Linux uses the platform application data directory,
with `WELD_CONNECT_STATE` available for isolated runs.

Create an invitation on the host with `weldctl --session weld-0 pair`, then scan
the QR code, paste the link or enter it manually. Compare the verification codes
and approve on the host. Saved hosts connect independently when the app opens;
host cards show connection status and the running-app count. Their catalogue
connections survive navigation between Hosts, pairing, the app list and playback.
The app shares a discovery endpoint per network profile, and creates decoders
when a stream is first opened. Failed connections retry with bounded exponential
backoff from one to thirty seconds. A healthy connection resets its retry history
after thirty seconds; **Retry now** advances a waiting attempt.

Each host opens into its running-window catalogue, with flat and
application-ID-grouped views. Selecting a window requests a
composited AV1/H.264 stream, tiled viewport sizing and 60 Hz presentation. Android
Back returns to the catalogue and releases the hoist. Current stream interaction
supports native touch; desktop primary-pointer input is translated to touch.

Interrupted playback has a ten-second recovery window. Automatic resume requires
the same source-service lifetime, window ID, surface identity and application ID.
The source-service lifetime is a random ID delivered in `DeviceWelcome`; matching
host/client builds are required for this wire change. After ten seconds, Station
returns to the app list and continues reconnecting the host. The user chooses
an app again after the deadline or a host restart. Back cancels stream recovery
while retaining the host connection.

Validation: the Pixel pairing/catalogue/stream flow was exercised with Steam;
the Linux shell and the shared Linux/Android live-stream probe were checked.
Connect store/grouping tests, shared startup-gate tests, Linux/Android Clippy,
the probe regression check and the existing mobile build checks passed. The
Wi-Fi investigation is recorded in [Session diagnostics](session-diagnostics.md#resolved-scenario-periodic-wi-fi-scan-stalls-2026-10-08).

Station reconnect validation (2026-10-29): seven client tests cover retry
ownership, two real independent Iroh hosts, saved-host startup, connection loss,
ten-second expiry, cancellation and host/window incarnation checks. The shared
session suites passed 195 tests. Linux Clippy and Android APK packaging passed.
A controlled Linux client paired with an isolated development compositor,
browsed its catalogue and played a Foot stream; stopping that compositor showed
the recovery overlay followed by the reconnecting app list. Restarting the host
restored its catalogue automatically and left stream selection to the user. Physical Android
disconnect/background/resume checks remain pending for this build.

The Linux UI test also exposed an upstream Blitz key conversion `todo!()` when
MCP whole-text injection used a synthetic physical keycode
(`blitz-shell/src/convert_events.rs`, pinned revision `d1b433e`). Standard evdev
key sequences completed pairing successfully. Track unknown-physical-key handling
when updating Blitz; QR/paste pairing on Android uses the native bridge.

Follow-up validation should cover repeated Android activity recreation,
background/resume, stream reopening and physical QR
scanning. Review identified host-label validation after approval and inconsistent
manual versus scanned device-name defaults as follow-ups. Activity recreation
also needs to verify that the previous session releases the state-directory lock.
Keyboard/IME, workspace/family grouping, thumbnails, remote application launch
and multi-window desktop presentation remain future client slices.


Individual-window portal capture and phone streaming share `SourceViews` in
`weld-client`. It retains protocol-neutral surface trees and assembles the same
viewport, popup placement, and input origins. Hoist wraps that implementation
with its session IDs; native image capture uses on-demand assembly without a
transport session. `weld-core` owns foreign toplevel identities, image-copy
protocol sessions, presentation claims, and destination-buffer lifetime.
Its window capture backend reuses `SourceCompositor` to draw directly into the
consumer's DMA-BUF (or an asynchronous SHM readback target), retaining source
leases until GPU completion. Bevy does not render window-capture frames.
