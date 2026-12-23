//! Shared helpers: a service with a test config, and the calls the tests make to it.

use crate::lookup::*;
use crate::service::Outgoing;

pub(super) const CLIENT: NodeId = NodeId(100);

pub(super) fn config() -> LookupConfig {
    LookupConfig {
        heartbeat_timeout: Duration::from_millis(1000),
        sync_journal: false,
        ..LookupConfig::default()
    }
}

pub(super) fn service(dir: &Path) -> LookupService {
    LookupService::open(dir, config()).unwrap()
}

/// Sends `message` from `from` at `now` and returns the reply, if any.
pub(super) fn call_from(
    s: &mut LookupService,
    from: NodeId,
    message: Message,
    now: u64,
) -> Option<Message> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from,
        request_id: 3,
        message,
    };
    s.handle(envelope, Time(now), &mut out);
    s.sync().unwrap();
    // Only the reply: a call may also send seal requests to block servers.
    let mut replies: Vec<_> = out.take().into_iter().filter(|m| m.to == from).collect();
    assert!(replies.len() <= 1, "{replies:?}");
    replies.pop().map(|m| {
        assert_eq!((m.to, m.request_id), (from, 3));
        m.message
    })
}

pub(super) fn call(s: &mut LookupService, message: Message, now: u64) -> Option<Message> {
    call_from(s, CLIENT, message, now)
}

pub(super) fn register_servers(
    s: &mut LookupService,
    ids: impl IntoIterator<Item = u64>,
    now: u64,
) {
    for id in ids {
        let reply = call_from(
            s,
            NodeId(id),
            Message::RegisterServer { blocks: Vec::new() },
            now,
        );
        assert!(matches!(reply, Some(Message::ServerRegistered { .. })));
    }
}

pub(super) fn client_id(s: &mut LookupService) -> u32 {
    match call(s, Message::RegisterClient, 0) {
        Some(Message::ClientRegistered { client_id }) => client_id,
        other => panic!("unexpected reply {other:?}"),
    }
}

pub(super) fn next_block(
    s: &mut LookupService,
    full: Option<u64>,
    failed: Option<u64>,
    now: u64,
) -> (u64, Vec<NodeId>) {
    match call(
        s,
        Message::NextBlock {
            full,
            failed,
            group: NO_GROUP,
        },
        now,
    ) {
        Some(Message::BlockAssigned { block_id, servers }) => (block_id, servers),
        other => panic!("unexpected reply {other:?}"),
    }
}

pub(super) fn state(s: &mut LookupService, block_id: u64) -> BlockState {
    match call(s, Message::Locate { block_id }, 0) {
        Some(Message::Located { state, .. }) => state,
        other => panic!("unexpected reply {other:?}"),
    }
}

/// Sends `message` from `from` at `now` and returns everything the service sends.
pub(super) fn send_all(
    s: &mut LookupService,
    from: NodeId,
    message: Message,
    now: u64,
) -> Vec<Outgoing> {
    send_with_id(s, from, 3, message, now)
}

pub(super) fn send_with_id(
    s: &mut LookupService,
    from: NodeId,
    request_id: u64,
    message: Message,
    now: u64,
) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    s.handle(
        Envelope {
            from,
            request_id,
            message,
        },
        Time(now),
        &mut out,
    );
    s.sync().unwrap();
    out.take()
}

pub(super) fn register_partition_servers(s: &mut LookupService, ids: &[NodeId], now: u64) {
    for &id in ids {
        let message = Message::RegisterPartitionServer {
            partitions: Vec::new(),
        };
        let out = send_all(s, id, message, now);
        assert_eq!(out[0].message, Message::PartitionServerRegistered);
    }
}
