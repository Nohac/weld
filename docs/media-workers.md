# Linux media worker isolation

On 2026-12-12 the AMD VCN ring timed out during a small H.264 window
recording. The kernel recovered the ring. Mesa called `abort` during encoder
teardown and took the compositor down with it. The cause of the timeout
remains open.

## Failure policy

Weld stops the affected recording or encoded hoist when its codec worker
exits, times out or reports a terminal error. A recording reports `failed`.
A live hoist follows the relay's disconnect and reclaim path, including
removing the remote windows. All streams on that backend can be affected.
Independent backends can keep running.

Start a new recording or reconnect and hoist again to get a fresh process,
codec state and output pool. For a connection established only at startup,
repeat the launch with a new connection. Weld never automatically resubmits
the failing frame. That could trigger another reset, and retrying a combined
recording and input operation could repeat user actions.

This boundary contains a userspace codec abort. A GPU reset can affect
several workers at once, and a device-wide failure can still disrupt the
compositor's own Vulkan work.

## Ownership and lifetime

`weldwm` starts children through `/proc/self/exe --internal-media-worker`.
The private entry point runs before ordinary argument handling and host
initialization. It verifies the inherited socket types and parent credentials.
The parent closes unrelated descriptors on exec. Children exit on channel
closure and request a kernel kill signal on parent death. Distribution still
requires one executable.

| Work | Lifetime |
| --- | --- |
| Recording or encoded hoist source | One child per encoder backend, started on first input. Multiple layers and codec generations share it. One frame can be in flight. |
| Desktop encoded hoist destination | One child per active decode lane. Up to four lanes per backend, two jobs per lane, with stream affinity. |
| VA-API capability probe | One short-lived child per probe. |
| Clip inspection or remux | One short-lived child per uncached operation. The parent supplies a manifest and read-only spool, rechecks authorization and receives an anonymous result file. |

Wayland, Vulkan composition, capture grants, timing, transport and recording
storage stay in the parent. FFmpeg and VA-API device creation, conversion,
codec work and teardown run in the children. Native local DMA-BUF hoisting
bypasses codecs. Independent player applications retain their own backends.

`weld-media-process` runs typed tarpc calls over a private Tokio Unix stream.
A separate Unix seqpacket socket carries `SCM_RIGHTS` descriptors, matched by
request serial and count. Only one exchange runs at a time on each channel.
The public control RPC and network wire formats are unchanged.

Live codec supervisors wait off the host loop. A pidfd watcher wakes the
host even if a child dies while its window is static. Codec RPCs have a
10-second deadline. Inspection allows 120 seconds, with authorization checks
every 100 ms. Teardown closes the RPC channel, allows 300 ms for graceful
exit, then kills and reaps a remaining child.

## Frame storage

The encoder registers DMA-BUF objects and their plane layout in a rotating
16-slot table. Open descriptors in the child pin the device and inode identity
until replacement. Repeat submissions can name a slot. The host retains a
separate lease on each input until encoding completes. On failure the
supervisor reaps the child and waits up to five seconds for outstanding
DMA-BUF fences. The host quarantines the input if it cannot confirm completion.

For encoded output, the parent owns a reusable `weld-media-shm::OutputPool`
per encoder. Initial capacity is two seconds of configured bitrate rounded
up to bytes, or 2,000,000 bytes at 8 Mbit/s and 4,000,000 at 16 Mbit/s.

1. The child retains the live FFmpeg packet and reports its exact length.
2. The parent reserves a contiguous range. If the packet exceeds the active
   mapping, the parent grows to the larger of twice its capacity and the
   packet length, constrained by the available budget. Active and retained
   mappings share a 64 MiB budget independent of the network packet limit.
   Occupied or fragmented space applies backpressure for up to ten seconds.
3. The parent grants one write by token, generation, offset and length. It
   sends the memfd once per generation. The child writes from the packet
   directly into that range. The parent publishes only after acknowledgement.
   On cancellation the grant remains reserved until the writer has exited.
4. The parent exposes the range as immutable `Bytes`. Iroh hands the header
   and payload to QUIC as separate owned chunks. The recorder writes to its
   spool. The final reference releases the range, including references held
   for retransmission. Replaced mappings stay readable through their last lease.

Size seals prevent truncation. The same-binary child is trusted to honor
exclusive write ranges. External peers never get the writable pool descriptor.
Packed CPU input and compressed decoder input use per-frame sealed files.
Local encoded hoisting also uses sealed packets. The desktop decoder returns
fresh XRGB DMA-BUFs that remain readable after child exit.

## Verification

Run the desktop suite for shared storage, transport and CPU-only supervisor
coverage. With a suitable render node, the hardware test exercises H.264
and AV1 through both process boundaries, compares against direct decoding
and reads retained images after decoder exit. The nested recording check can
kill one of two private encoders and verify input, the other clip, later
recordings and host shutdown.

```sh
cargo test-desktop --locked --offline
WELD_TEST_RENDER_NODE=/dev/dri/renderD128 cargo test --locked -p weldwm -p weld-media-process --test hardware
uv run check-window-recording --worker-failure
```

Forced worker exit exercises process isolation without inducing a GPU reset.
