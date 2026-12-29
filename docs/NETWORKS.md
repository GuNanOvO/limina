# Networks and shared topology

This document describes the network layer added in 0.3.26. It is the contract
for the daemon, mesh, and agent; it is intentionally stricter than the old
pairwise mesh.

## Terms

- **Network**: a durable group of two or more nodes with one shared topology.
  A network has a random 128-bit id, a display name, a membership epoch, and a
  closed tombstone flag.
- **Active network**: the only network whose peers the mesh may dial, accept,
  or forward input for. A node may store many networks; at most one is active.
- **Member**: a node in a network, represented by a pinned TLS certificate,
  address hint, and a `PeerId`.
- **Invitation**: an 8-digit SPAKE2 code shown by any member of the active
  network. The code is a one-time bearertoken for that network, not a global
  admission token.
- **Topology**: the physical arrangement. Each node has at most one neighbour
  on Left/Right/Top/Bottom. An edge is stored twice and must be reciprocal:
  `A.right = B` requires `B.left = A`.
- **Capture**: a per-session switch for this node's own physical keyboard and
  pointer. Capture on permits local physical input to leave for a linked node;
  capture off keeps it local. Capture does not gate membership, reachability,
  or whether this node accepts injected input.
- **Link (lease)**: a temporary, accepted association between a source and a
  target. The source sends its captured physical input; the target injects it.
  A node has one outbound link (the node it operates). Inbound links are
  limited to one source in the default exclusive conflict mode and may include
  multiple sources in blend mode.
- **Focus**: the node the UI presents as the current operating target. It is a
  projection of the active link, kept for display, compatibility, and emergency
  recovery; it is not the authority that admits input.

## Lifecycle

### Create and join

1. A node with no active network shows a code. `PairStart` binds one pairing
   listener for 120 seconds and advertises the pairing state; explicit
   `PairingTarget::{Auto, JoinActiveNetwork, CreateNewNetwork}` intent is
   exchanged during pairing, and the target network is created/selected only
   after the negotiated intent is accepted.
2. The joining node dials the member's pair address and enters the code.
   Pairing v2 starts with `PairingOffer { version: 2, session_id }`, runs
   SPAKE2 with role/session-bound identities and directional confirmation
   tags, and then exchanges the self-signed Ed25519 certificate, device name,
   session port, network id/name, and explicit
   `PairingIntent::{Auto, JoinActiveNetwork, CreateNewNetwork}` inside
   ChaCha20-Poly1305-encrypted metadata frames, followed by an encrypted
   acknowledgement. Receivers verify the certificate/SPKI-derived peer id and
   resolve the negotiated network intent before committing membership.
3. The inviter pins the joiner into `peers.toml` under that network id, adds a
   topology node, and places it on a free side. It sends a full
   `NetworkSnapshot` to connected members; the joiner gets the snapshot on its
   first mesh connection.
4. Every member adds missing peer records from the snapshot, pins them, and
   dials. The mesh converges to a full mesh over the active network.
5. Joining a different network makes it active, turns local capture off, drops
   existing links and old mesh sessions, and marks the previous network away
   while preserving its stored membership. Switching back applies the same
   transition in the other direction.

### Capture, away, leave, close

| Action | Local effect | Remote effect |
|---|---|---|
| Capture off (`capture off`; *Pause capture*) | Release captured devices and injected keys/buttons; stop forwarding local physical input; keep local input local. Inbound injection and the return edge stay available. | None. The node remains connected and can still be a target. |
| Capture on (`capture on`) | Permit local physical input to cross to a target once a link is accepted. It does not create a link by itself. | None. |
| Away (`away`, `network pause`; return with `resume-network` or `network resume`; *Away from network*) | End links touching this node; stop capture; keep local input local. Membership and mesh sessions remain. | Existing links end; peers see this node as away and it is neither a target nor a source. |
| Leave network | Remove the active network's local memberships and topology; stop capture; end links; drop sessions; no active network. | Live members receive `NetworkMemberLeft`, remove the peer, record a removal tombstone in `removed_members`, and end links to it. Offline members learn nothing until they reconnect. |
| Remove member (`NetworkRemoveMember`) | Any member may remove another member of the active network (equal-member authority). The local daemon records the target in `removed_members`, bumps the membership epoch, drops the peer pin and topology node (bridging surviving edges), broadcasts a higher-epoch `NetworkSnapshot`, and disconnects the target. | Connected members apply the higher-epoch snapshot, remove the peer and pin, remember the removed member, and disconnect. The removed target receives the snapshot that omits it, exits the network, drops its pins, and must be added again; offline members converge on reconnect. Stale same/older-epoch snapshots cannot resurrect a tombstoned member. |
| Close network | Broadcast `NetworkClosed`, stop capture, end links, drop sessions, remove memberships, retain a closed tombstone. | Connected members do the same and retain the tombstone. A closed id cannot be invited or resurrected; durable tombstones are re-announced after handshake when a member reconnects through another shared network. |

`Settings.auto_resume` re-enables capture after login for this user; it is a
user preference, not a membership operation. A logout or user-unit restart
stops capture only, so the system daemon and helper keep running.

The tray close button follows the local **When closing the window** setting:
hide to the tray, ask, or quit. **Quit Limina** is a full exit: it releases
active leases and local capture, stops the daemon/helper and bridge, and exits
the tray. If an active cross-screen link exists, the tray asks first. On Linux,
a system daemon survives a bare tray crash by design; the user-unit
`ExecStopPost` stops the bridge, and a later full quit stops the daemon/helper.
Portable mode has no system service: quitting sends `Shutdown` to its child
daemon and bridge, and the Windows Job Object kills any remaining child tree.

Reconnect (`limina reconnect`, or automatic re-dial after a mesh failure)
rebuilds mesh sessions only. It does not choose a focus target or restore a
link: dropping the sessions also drops the links they carried, input returns to
the node that produced it, and the next real edge crossing creates a new link.
Away is not cleared by reconnect; resuming is explicit. Resuming from away
makes the node available again, but it does not restore a focus target or a
link; the next real edge crossing creates a new one.

Transport hardening: all mesh traffic runs over QUIC/TLS 1.3 on UDP 29381
(ALPN `limina/1`) carrying LWP v1. The QUIC client opens the sole Lane 2
handshake stream (`SessionHello`/`SessionReject`, 5 second timeout) and opens
Lane 1 only after both sides validate the handshake; pre-auth datagrams or
extra lanes close with `CLOSE_PROTOCOL_VIOLATION (0x05)`. TLS 1.3 disables
0-RTT, session tickets, and resumption. The server validates peer certificates
against a dynamic trusted-member table and closes removed members with
`CLOSE_UNTRUSTED_OR_REMOVED (0x02)`. Duplicate connections are resolved
deterministically in favour of the connection initiated by the lower `PeerId`.
Lane 0 carries big-endian pointer and calibration datagrams; Lane 1 carries
ordered postcard input frames with bounded sparse-key tail/reorder state;
Lane 2 carries definite-length CBOR control frames; Lane 3/4 carry
self-delimited clipboard/file bulk streams. QUIC path samples provide
windowed RTT, loss, path-MTU, and address-migration diagnostics. Outbound
pointer batches use a phase-locked, link-adaptive coalescing window (1 ms
base, 1–8 ms bounds) with a token bucket (125–1000 pps), while keys, buttons,
and wheel frames flush immediately. Pairing limits concurrent handshakes and
serializes throttle accounting; clipboard sync is allowed only while the
network is active, the session is allowed, and neither lock-down nor sleep is
set.

## Discovery

LAN discovery is only a candidate hint and never grants trust or admits a
session. Two mechanisms run in parallel and are merged/deduplicated by peer
identity, source address, and pairing port:

- **Broadcast discovery** uses UDP 29383 with the existing `LIMINA-DISCOVERY-V2`
  announcements. `LIMINA_DISCOVERY_INCLUDE`, `LIMINA_DISCOVERY_EXCLUDE`, and
  `LIMINA_DISCOVERY_TARGET` control interface selection and directed probes.
- **mDNS / DNS-SD** advertises and queries `_limina._udp.local.` on
  `224.0.0.251:5353` (IPv4). Each selected interface gets its own socket and
  multicast route; when the interface filter selects no interface, mDNS does
  not fall back to the OS default route. Optional IPv6 bind/join support exists,
  but query/advertise helpers remain IPv4-only.

mDNS packets carry PTR/SRV/A/AAAA/TXT records for the current mesh and pairing
ports. TXT includes `v=1`, the full peer id, device name, pairing port,
pairing state, and a short network hash; `psid` is present only while the node
is actively showing a pairing code (`pairing=1`). Responses are bounded to 1500
bytes, jittered by 20–120 ms, rate-limited per source and globally, and DNS
name compression pointers are rejected after 16 hops. Malformed or oversized
packets are dropped. Discovery candidates (broadcast or mDNS) never create
trust, focus, or membership; connecting still requires the one-time SPAKE2
pairing exchange and pinned Ed25519 mutual TLS.

On trusted LAN or VPN interfaces, allow UDP 5353 in addition to UDP 29383 so
mDNS discovery works; firewalls may block mDNS independently of broadcast
discovery. Discovered addresses are merged into the candidate list for nearby
devices and pairing, but production discovery results are not yet written into
the peer candidate store: that store currently learns addresses from pinned
configuration and successful connections. Any future discovery-fed candidates
remain untrusted routing hints and are capped/sorted by the same peer-endpoint
policy.

## Input links and capture

Capture and participation are separate. Capture decides only whether this
node's own physical keyboard and pointer may enter the network; it does not
decide membership, reachability, or whether the node accepts remote input.

- **Capture on** allows local physical input to be offered to a target. It does
  not move control by itself: the target must accept the link first, and local
  input stays local until it does.
- **Capture off** releases the local grab and stops forwarding. It does not make
  the node away, does not block inbound injection, and does not end membership:
  a capture-off target still accepts input from an accepted source, and a
  pointer injected onto it can still leave through its entry edge to return
  control to the source. While capture is off, no local physical input is
  forwarded even if an outbound link exists.
- Only the node that produces physical input needs capture on. Capture is not
  shared state, and a target does not need to enable capture in order to be
  operated.

A link is directional. Each node has one outbound link (the node it operates);
inbound links are limited to one source in exclusive mode and may include
multiple sources in blend mode. Links on different nodes are independent:
`A -> C` and `D -> E` can be active at the same time. A pair cannot hold links
in both directions at once; simultaneous claims resolve to one direction.

The tray and `limina status` show the machine this node is operating
(outbound) and the machine operating it (inbound).

The target, not the source, decides whether to accept a link. It refuses a
claim when the node is away, locked without explicit opt-in, already controlled
by another source in exclusive mode, or in cooldown after local preemption. It
ends active inbound links when the node becomes away, locks without explicit
opt-in, or loses the peer. A source that is refused, times out, or loses the
connection stops forwarding and keeps input local. Refusal and drop reasons
are reported in status and UI, not only in logs.

In exclusive mode, local physical input on an injected target takes priority:
a local key or button cancels the inbound link, releases injected keys and
buttons, and keeps the node local; with pointer preemption enabled, pointer
movement does the same. The source returns to local input and does not gain
control of the target in exchange. In blend mode local and remote input
coexist, and multiple accepted sources can operate the target concurrently.

A link returns when the pointer leaves the target through the edge it entered.
Arriving at that edge is not enough to bounce the pointer back: the pointer
must first move into the target, then leave through the same edge. The entry
edge arms only after 12 logical pixels of inward motion, and edge pushing uses
a leaky integrator with a 12-pixel pullback cancel threshold.

Edge and pointer policy is owned by the physical input source. `LeaseClaim`
carries optional `edge_push_px`, `edge_dwell_ms`, `corner_deadzone_px`, and
`pointer_scale_milli`; a `LeasePolicy` control message updates the active
source's values while a link is active. The target holds the reply while an
inbound edge push or dwell is pending, checks remote held buttons, feeds raw
pre-scale displacement into the push barrier, and then applies the lease's
source-resolved pointer multiplier. Return and multi-hop handoff paths use the
same source policy instead of the target's local pointer scale.

Focus is a UI and compatibility projection derived from links, not the
authority that admits input; a focus update alone neither creates nor ends a
link. The local emergency shortcut always works: it cancels every link that
touches this node and returns local control without requiring agreement from
another node.

## Topology algorithm

`TopologyAnnounce { revision, author, nodes, edges }` is the only global
topology value.

- Local edits increment the Lamport revision and set `author = local`.
- Revisions compare lexicographically by `(revision, author_id)`. A stale or
  equal snapshot is ignored; concurrent edits converge deterministically.
- Each node carries bounded `hidden_outputs` (at most 16, deduplicated,
  ascending). Display projection first determines real/fallback output geometry
  and then removes hidden outputs; a node whose outputs are all hidden produces
  no effective outputs and never resurrects fallback output 0. Canvas position
  sync skips all-hidden nodes and restores edges when output visibility returns.
- Validation rejects: more than 64 nodes, empty/oversized names, unknown
  nodes, self edges, two edges from the same node/side, two links between the
  same pair, and missing reciprocal edges.
- The local four-edge `Layout` is a projection of the global graph for the
  local node. Link resolution evaluates only that local projection; the
  network-wide graph remains authoritative for topology.
- Every `SetTopology` request must contain the required `expected_network_id`
  and `expected_revision` compare-and-swap guards, and exactly the active
  member set; remote `Topology` messages must be authored by the connected
  sender and contain no non-members.
- Membership changes (join/leave/name) also bump the topology and stamp the
  local author before being gossiped.
- Snapshot gossip uses controlled pin refresh: a member with a valid
  self-signed Ed25519 certificate whose derived peer id matches may refresh its
  name, address, session port, and certificate for the same `(network, peer)`.
  A directly connected peer keeps its verified direct address rather than
  accepting stale gossip; missing members are added. Removal still requires a
  higher membership epoch and persists a `removed_members` tombstone.
- `NetworkSnapshot.network_name` carries the authoritative active display name;
  renaming a network bumps the membership epoch and broadcasts a fresh snapshot
  so connected members converge and stale names cannot revert a rename.
  Conflicting same-epoch names use a deterministic lexicographic tie-break and
  rebroadcast the winning name. Snapshots also carry bounded `removed_members`
  tombstones so same-epoch concurrent removals converge without re-adding
  departed members or climbing epochs forever; a removed peer is pruned before
  the outgoing snapshot is built, so it receives a snapshot omitting itself and
  leaves the network. A topology-bearing snapshot's topology node set must
  match its member set or the snapshot is rejected with a sync diagnostic.
- Active leave (`NetworkMemberLeft`), admin removal, and newer-epoch snapshot
  pruning all converge PeerStore and Topology together and broadcast a full
  snapshot; a topology-only message that drops known members is ignored until a
  snapshot reconciles membership. Membership epochs advance only on a local
  authoritative change, never as an extra receiver-side bump after applying a
  remote snapshot; same-epoch divergent snapshots merge and retry on races.

## Persistence

- `networks.toml`: active id, network name, closed tombstone, membership
  epoch, per-network `removed_members` tombstones, and the last topology
  snapshot. Writes are temp + rename.
- `peers.toml`: peer records include `network_id`, a mandatory verified
  Ed25519 certificate, and optional `pinned_address` plus bounded
  `candidate_addresses` (Pinned/Learned/Discovered, at most 8, deduplicated and
  ordered pinned-first then lower RTT/recent). The legacy `address` field stays
  synchronized with the preferred address. Existing pins are protected across
  snapshot merges, upserts, and connected-address updates. The same peer id may
  appear once per network; all network-aware lookups use `(network, peer)`.
  Dialing tries a pinned address first and only falls back after a failed
  attempt, then uses 250 ms staggered Happy-Eyeballs probing with at most two
  concurrent attempts per peer; the first authenticated success cancels the
  rest.
- The local layout is projected in memory from the authoritative topology and
  live reported outputs; it is not persisted to disk.
- Network ids are mandatory explicit values: empty ids are rejected and no
  legacy network migration is performed.

## Adversarial invariants

1. A session can only exist for the active network. The mesh listener pins
   only active-network certificates, `SessionHello` carries the network id, and a
   session that finishes a handshake after a switch re-checks the live network
   before it is installed. Mesh events carry the network id and are ignored
   after a switch.
2. A message from an inactive/closed network never reaches link, input, or
   topology handlers. Sessions are cancelled on network switches, not merely
   removed from a map.
3. Network close is accepted only from the authenticated session peer, and
   that peer must be a member. A closed id is a permanent tombstone.
4. A voluntary `NetworkMemberLeft` is accepted only when the named peer is the
   sending peer. Equal-member removal happens only through the local
   `NetworkRemoveMember` control command, persists a per-network
   `removed_members` tombstone, and propagates via a higher-epoch
   `NetworkSnapshot`; stale same/older-epoch snapshots cannot resurrect the
   removed member.
5. Topology nodes must be active members; edges must be bilateral and
   unambiguous; `u64::MAX` revisions are rejected.
6. Input batches are bounded to 512 events and deduplicated by
   `(source, epoch, seq)`; the source must equal the TLS peer.
7. A link claim must name a directly connected active member. Only the target
   admits an inbound link: one source in exclusive mode, or bounded multiple
   sources in blend mode. A stale release or rejection cannot clear a newer
   link.
8. Pairing is single-use and short-lived. The code is confirmed through SPAKE2
   and directional tags before metadata; the network id/name, certificate, and
   intent travel in ChaCha20-Poly1305-encrypted metadata authenticated by the
   transcript, so a code cannot be replayed into another network.
   `__inactive__` is reserved and cannot be a stored network id.
9. Leave/Close control commands carry the target network id and are rejected if
   that network is no longer active. Snapshot pins allow controlled metadata
   refresh for verified matching certificates while preserving connected direct
   addresses; membership removal propagates through higher membership epochs and
   persisted `removed_members` tombstones, with full snapshots on leave/removal.
10. LWP v1 requires protocol major `1`, an intersecting supported minor
    range, and `CAP_INPUT_V1`; optional capabilities gate their frames and
    lanes. Incompatible versions or network ids receive a structured
    `SessionReject` and close code, malformed frames close with `0x05`, and
    the refusal is reported through structured `LastPeerError` in `Status` and
    `limina diag`. There is no legacy wire protocol or compatibility path.

## Protocol negotiation

LWP v1 `SessionHello` negotiates protocol major/minor and capabilities.
Major must be `1`, the minor range must intersect, and `CAP_INPUT_V1` is
mandatory; optional bits enable sparse-key tailing, calibration, clipboard
lanes, file bulk lanes, and LZ4 chunk compression. Unknown or malformed frames
close the session with `CLOSE_PROTOCOL_VIOLATION (0x05)`. Certificate or
trust-table failures close before application frames; local diagnostics record
`certificate_mismatch`, `tls_handshake`, or `unauthenticated`.

| Condition | Result |
|---|---|
| Valid LWP v1 peer in the active network | Full session; capabilities are intersected. |
| Incompatible major or non-intersecting minor | `SessionReject(VersionMismatch)` and `CLOSE_VERSION_MISMATCH (0x04)`. |
| Wrong network id | `SessionReject(NetworkMismatch)` and `CLOSE_NETWORK_MISMATCH (0x03)`. |
| Untrusted or removed certificate/member | TLS rejection or `CLOSE_UNTRUSTED_OR_REMOVED (0x02)`. |
| Unknown flags/type/lane or malformed frame | `CLOSE_PROTOCOL_VIOLATION (0x05)` with structured diagnostics where available. |

## Known limits

- **Partitioned close**: a member that is offline when another member closes
  the network cannot receive the tombstone until it can exchange a message
  with a live member, for example by reconnecting through another shared
  network or being paired into a new one. Live members re-announce durable
  tombstones after each handshake. A node with no shared channel remains
  isolated with a stale active network; there is no out-of-band tombstone
  channel yet. Do not treat close as instantaneous on an offline node.
- One TLS identity is still global per installation; network isolation is by
  session admission and pin filtering, not by per-network credentials.
- Membership epochs are persisted; close tombstones and per-network
  `removed_members` tombstones are authoritative over stale membership
  snapshots. Concurrent joins are merged by snapshots; a full per-member
  OR-set/epoch protocol is future work.
- Addresses remain routing hints captured at pairing time, pinned by the user,
  or learned from successful connections; there is no NAT-traversal or
  endpoint-exchange protocol. Discovery results are not yet fed into the peer
  candidate store (see Discovery).
- mDNS discovery is candidate-only and IPv6 mDNS query/advertise is not
  implemented; Windows/macOS multicast routing and multi-interface behavior
  require live-platform verification. Explicit direct file/folder sending
  shares Lane 4 bulk transport with clipboard files but uses a separate
  control/offer route: the daemon never receives local file paths, receiver
  acceptance obeys lock/sleep/Away/network safety gates independently of the
  clipboard mode, and the clipboard state/content is not overwritten.
