# Signaling Context

Optional, minimal self-hostable `iroh-relay` and blind encrypted store-and-forward relay for Hirn (postponed for v1 LAN-only sync).

## Language

**Relay Server**:
The minimal Rust relay companion (`axum` + `tokio` + embedded `iroh-relay`) providing optional WAN rendezvous and packet forwarding when direct LAN or P2P connections are unavailable.
_Avoid_: Signaling server, TURN server, Coordinator

**Encrypted Relay Queue**:
An append-only store-and-forward queue holding opaque Blind Relay Envelopes for asynchronous offline Device synchronization with zero plaintext inspection.
_Avoid_: Message broker, Cloud vault, Backup store
