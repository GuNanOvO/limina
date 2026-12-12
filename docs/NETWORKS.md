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

## Lifecycle

### Create and join

1. A node with no active network shows a code. `PairStart` creates an active
   network (or uses the current active one), binds one pairing listener for
   120 seconds, and advertises `{network_id, network_name}` in status.
2. The joining node dials the member's pair address and enters the code. The
   SPAKE2 proof now binds the network id and display name as well as the cert,
   key, role, certificate, and session port.
3. The inviter pins the joiner into `peers.toml` under that network id, adds a
   topology node, and places it on a free side. It sends a full
   `NetworkSnapshot` to connected members; the joiner gets the snapshot on its
   first mesh connection.
4. Every member adds missing peer records from the snapshot, pins them, and
   dials. The mesh converges to a full mesh over the active network.
5. A node that already has an active network stores a newly joined network as
   **inactive**. Switching networks suspends capture first, drops all old mesh
   sessions, and reloads the new network's peers/topology.

### Pause, leave, close

| Action | Local effect | Remote effect |
|---|---|---|
| Pause (`Suspend`) | Release physical grabs; release injected keys; stop outbound capture. Inbound injection remains available. | None. The node can still be a focus target. |
| Leave network | Remove the active network's local memberships and topology; stop capture; drop sessions; no active network. | Live members receive `NetworkMemberLeft` and remove the peer. Offline members learn nothing until they reconnect. |
| Close network | Broadcast `NetworkClosed`, stop capture, drop sessions, remove memberships, retain a closed tombstone. | Connected members do the same and retain the tombstone. A closed id cannot be invited or resurrected. |

`Settings.auto_resume` is a user preference, not a membership operation.
Signals from logout or a user-unit restart send only `Suspend`; the explicit
Quit dialog is the only path that sends `Shutdown` to the system daemon/helper.

## Topology algorithm

`TopologyAnnounce { revision, author, nodes, edges }` is the only global
topology value.

- Local edits increment the Lamport revision and set `author = local`.
- Revisions compare lexicographically by `(revision, author_id)`. A stale or
  equal snapshot is ignored; concurrent edits converge deterministically.
- Validation rejects: more than 64 nodes, empty/oversized names, unknown
  nodes, self edges, two edges from the same node/side, two links between the
  same pair, and missing reciprocal edges.
- The local four-edge `Layout` is a projection of the global graph for the
  local node. Focus routing still evaluates only that local projection.
- Every `SetTopology` request must contain exactly the active member set;
  remote `Topology` messages must be authored by the connected sender and
  contain no non-members.
- Membership changes (join/leave/name) also bump the topology and stamp the
  local author before being gossiped.
- Snapshot gossip is **insert-only**: it never replaces an existing
  certificate/address for a `(network, peer)` pair. A missing member is added;
  an existing pin can only be changed by explicit pairing.

## Persistence

- `networks.toml`: active id, network name, closed tombstone, membership
  epoch, and the last topology snapshot. Writes are temp + rename.
- `peers.toml`: peer records now include `network_id`. The same peer id may
  appear once per network; all network-aware lookups use `(network, peer)`.
- `layout.json` remains a local projection cache; it is rebuilt from the
  topology and is not the source of truth.
- Legacy `peers.toml` records without `network_id` migrate to the `legacy`
  network. The old local layout is projected into that network's topology.

## Adversarial invariants

1. A session can only exist for the active network. The mesh listener pins
   only active-network certificates, `Hello` carries the network id, and a
   session that finishes a handshake after a switch re-checks the live network
   before it is installed. Mesh events carry the network id and are ignored
   after a switch.
2. A message from an inactive/closed network never reaches focus, input, or
   topology handlers. Sessions are cancelled on network switches, not merely
   removed from a map.
3. Network close is accepted only from the authenticated session peer, and
   that peer must be a member. A closed id is a permanent tombstone.
4. Member leave is accepted only when the named peer is the sending peer; a
   member cannot evict another member.
5. Topology nodes must be active members; edges must be bilateral and
   unambiguous; `u64::MAX` revisions are rejected.
6. Input batches are bounded to 512 events and deduplicated by
   `(source, epoch, seq)`; the source must equal the TLS peer.
7. Focus owner claims must name a directly connected active member. A takeover
   may only name the sender or receiver. Focus generation is not advanced by a
   rejected claim.
8. Pairing is single-use and short-lived. The network id/name are part of the
   authenticated transcript, so a code cannot be replayed into another
   network. `__inactive__` is reserved and cannot be a stored network id.
9. Leave/Close control commands carry the target network id and are rejected if
   that network is no longer active. Network snapshots are insert-only.
10. `MESH_VERSION` is 6; a peer with another wire version is rejected at the Hello instead of
    repeatedly failing on unknown network messages.

## Known limits

- **Partitioned close**: a member that is offline when another member closes
  the network cannot receive the tombstone until it can exchange a message
  with a live member. It remains isolated with a stale active network; there is
  no out-of-band tombstone channel yet. Do not treat close as instantaneous on
  an offline node.
- One TLS identity is still global per installation; network isolation is by
  session admission and pin filtering, not by per-network credentials.
- Membership epochs are persisted but only close tombstones are currently
  authoritative over stale membership snapshots. Concurrent joins are merged
  by snapshots; a full per-member OR-set/epoch protocol is future work.
- Addresses are still routing hints captured at pairing time; there is no
  NAT-traversal or endpoint-exchange protocol.
- The topology editor chooses automatic positions; card coordinates are a
  local view and intentionally not synced.
