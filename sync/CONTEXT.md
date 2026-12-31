# Sync Context

Peer-to-peer device trust, out-of-band pairing, multiplexed transport, and offline synchronization across Hirn hosts.

## Language

**Device**:
A single Hirn installation (Desktop, Assistant, or headless CLI) with its own persistent cryptographic identity.
_Avoid_: Node, Client, Account, Replica

**Device ID**:
The public cryptographic identifier that uniquely names and authenticates a Device across the mesh.
_Avoid_: Peer ID, Node ID, Endpoint ID

**Device Roster**:
The mesh-replicated registry of trusted Devices, their roles, and permanent revocation tombstones shared among a user's paired Devices.
_Avoid_: Peer list, Allowlist, Account

**Introducer Device**:
A Desktop or headless CLI Device permitted to automatically introduce newly paired Devices to the rest of the user's mesh; Mobile Devices cannot act as Introducer Devices.
_Avoid_: Admin device, Root node, Master

**Revocation**:
A permanent tombstone in the Device Roster removing a compromised or retired Device from the mesh so offline peers cannot resurrect it.
_Avoid_: Unpair, Kick, Soft delete

**Pairing Ticket**:
A short-lived, single-use out-of-band credential carrying a Device ID, reachability hints, and a one-time pairing secret for zero-click mutual pairing.
_Avoid_: Invite link, Auth token

**Project Slug**:
An immutable, human-chosen identifier binding local folders across Devices to the same synced Project independently of local directory names or paths.
_Avoid_: Vault ID, Project Name, Folder Name

**Blind Relay Envelope**:
An opaque message encrypted directly to each authorized recipient Device so an untrusted relay can store and forward offline updates without inspecting content or holding shared Project keys.
_Avoid_: Vault-key packet, Shared secret envelope

**Device Connection**:
The single authenticated, persistent peer-to-peer link between two paired Devices over which typed Channels are multiplexed.
_Avoid_: Socket, Tunnel, Session

**Channel**:
A typed logical stream (`data-sync`, `data-rpc`, `acp`) multiplexed over a Device Connection with independent flow control.
_Avoid_: Topic, Pipe, Subprotocol

**Host Runtime**:
The thin Desktop or headless CLI layer above `hirn-data` and `hirn-sync` that owns the Project file watcher, single-instance host lock, local IPC server, and sync lifecycle.
_Avoid_: Daemon, Background service, Server
