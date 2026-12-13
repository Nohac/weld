# Isolating Linux media workers

## Decision and scope

Keep one installed `weldwm` executable. Start a private child of the same
executable per active encoding backend. A backend can serve multiple surface
streams and many codec generations. Both window recording and encoded hoisting
use this boundary. Keep the native local hoist path independent.

On 2026-12-12 the kernel attributed a VCN timeout to weldwm during a small
H.264 recording. The ring recovered, but the Mesa submission thread called
`abort` while the encoder closed. The host was joining that worker. The first
goal is to contain a process-local abort and keep the host responsive. Multiple
sessions may lose their contexts in the same reset. A device-wide reset may
still affect compositor rendering. The cause of the hang remains open.

## Implementation status

The first slice implements the parent allocator and immutable payload leases
in `weld-media-shm`. The existing Iroh send path accepts owned chunks and the
local encoded receiver maps sealed packets. These continue to work with
in-process encoders. The process test uses a CPU writer with an inherited
descriptor and a private control socket. Production process supervision,
worker RPC, descriptor registration and direct FFmpeg output into the pool
remain to be implemented.

## Ownership

- Dispatch the private worker entry point before normal compositor startup.
  The application supplies the executable. A supervisor owns private channels,
  startup, deadlines, exit observation, termination and asynchronous reaping.
  Close unrelated descriptors on exec. Child work ends on parent disconnect.
- Keep Wayland, Vulkan source composition, capture grants, input, pacing,
  budgets, transport and recording storage in the parent. Keep Iroh connections
  alive across codec failures where session policy permits.
- Run FFmpeg, VA-API device creation, hardware conversion and codec teardown in
  the child. Preserve the bounded, nonblocking encoded backend interface.
  Use the existing Tokio and tarpc stack for typed commands and replies.
  Keep the private worker contract separate from the public control API.
- Reuse the Unix seqpacket and SCM_RIGHTS mechanics in `weld-hoist-local` for
  allocation registration. Match descriptors to metadata in the same packet,
  acknowledge registration before use and scope IDs to one worker incarnation.
  Give composed targets their own allocation identities. Hold each individual
  input lease through completed GPU use. Worker death alone does not establish
  GPU completion. Retire or quarantine unsynchronized targets.
- Preserve the current wire header and send an owned compressed payload through
  Iroh. A send completing can leave QUIC holding a reference for retransmission.
  Release the region on the last reference, including cancellation. Keep the
  recording spool bounded and release its reference after writing.

## Shared output contract

The parent owns a pool per worker. Size its first mapping for two seconds of
configured bitrate, rounded up to whole bytes. For 8 and 16 Mbit/s that gives
2,000,000 and 4,000,000 bytes. This is a starting size. Neither the codec's
rate-control reservoir nor the protocol packet ceiling sets the pool size.

1. Get the exact compressed length while the FFmpeg packet is still live.
   Reserve a contiguous region. A possible fast path is to offer a free span
   with the request and renegotiate only if the worker needs more space.
2. For an individual packet larger than the active mapping, replace the mapping
   with one sized to the larger of twice its capacity and the packet length,
   subject to the independent memory budget. Register the new descriptor once.
   Existing readers keep the old mapping alive. Never remap underneath them.
3. Treat occupied or fragmented space as backpressure. Charge live retired
   mappings against the same budget. Fail an impossible request explicitly.
   Pause admission and wake on returned capacity. Never block the host loop.
4. Grant a single writer exclusive access to the reserved range. Copy the
   compressed packet directly there, avoiding an intermediate vector. Publish
   only after the matching write completes. Prevent stale or duplicate writes.
   Cancellation must retain the grant until the writer is quiescent or dead.
5. Expose immutable payloads to consumers. A restarted worker gets fresh
   memory. The old mapping must remain readable until its final lease drops.

Treat the private same-binary worker as a trusted participant in the write
protocol. Size seals prevent truncation. They cannot enforce exclusive range
ownership. Keep this contract out of public client and network protocols.

## Delivery and verification

1. Implement reusable Linux shared memory and test growth, pressure, out-of-order
   release and process death with outstanding readers. Carry owned payloads
   through recording and Iroh without changing wire bytes.
2. Extract descriptor registration, add worker dispatch and supervision, and
   connect the shared encode backend. Move capability probing out of the host.
   Exercise real child exit, hang, cancellation, descriptor cleanup and restart
   with a CPU fixture before hardware validation.
3. Fail the affected recording on worker loss. For live hoists, invalidate
   generations and require a fresh keyframe or reclaim. Bound restart attempts.
   Verify an unrelated stream and desktop input continue after a worker abort.
4. Isolate native decoding and recording inspection/export separately. Verify
   DMA-BUF lifetime after decoder exit. Measure latency, retained memory and
   descriptor counts under congestion and repeated short recordings.

See [Architecture](architecture.md) for implemented boundaries.
