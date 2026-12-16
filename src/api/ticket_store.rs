use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::Rng;
use serde::Serialize;
use tokio::sync::Mutex;

const TICKET_BYTES: usize = 32;
const TICKET_TTL: Duration = Duration::from_secs(45);
const MAX_PENDING_TICKETS: usize = 8192;
const PRUNE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Default)]
pub struct WsTicketStore {
    inner: Arc<Mutex<Tickets>>,
}

#[derive(Default)]
struct Tickets {
    entries: HashMap<String, WsTicket>,
    last_pruned: Option<Instant>,
}

#[derive(Clone)]
pub struct WsTicket {
    pub subject: String,
    expires_at: Instant,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WsTicketResponse {
    pub ticket: String,
    pub expires_in: u64,
}

impl WsTicketStore {
    pub async fn issue(&self, subject: String) -> Option<WsTicketResponse> {
        let mut tickets = self.inner.lock().await;
        let now = Instant::now();
        if tickets
            .last_pruned
            .is_none_or(|last| now.duration_since(last) >= PRUNE_INTERVAL)
        {
            tickets.entries.retain(|_, ticket| ticket.expires_at > now);
            tickets.last_pruned = Some(now);
        }
        if tickets.entries.len() >= MAX_PENDING_TICKETS {
            return None;
        }
        let ticket = generate_ticket();
        tickets.entries.insert(
            ticket.clone(),
            WsTicket {
                subject,
                expires_at: now + TICKET_TTL,
            },
        );
        Some(WsTicketResponse {
            ticket,
            expires_in: TICKET_TTL.as_secs(),
        })
    }

    pub async fn consume(&self, ticket: &str) -> Option<WsTicket> {
        let ticket = ticket.trim();
        if ticket.is_empty() {
            return None;
        }

        let ticket = self.inner.lock().await.entries.remove(ticket)?;
        (ticket.expires_at > Instant::now()).then_some(ticket)
    }
}

fn generate_ticket() -> String {
    let mut bytes = [0_u8; TICKET_BYTES];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ticket_can_only_be_consumed_once() {
        let store = WsTicketStore::default();
        let issued = store.issue("subject-1".to_owned()).await.unwrap();

        let first = store.consume(&issued.ticket).await;
        assert_eq!(
            first.as_ref().map(|ticket| ticket.subject.as_str()),
            Some("subject-1")
        );
        assert!(store.consume(&issued.ticket).await.is_none());
    }

    #[tokio::test]
    async fn rejects_empty_and_expired_tickets() {
        let store = WsTicketStore::default();
        assert!(store.consume("   ").await.is_none());
        store.inner.lock().await.entries.insert(
            "expired".into(),
            WsTicket {
                subject: "old".into(),
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
        assert!(store.consume("expired").await.is_none());
        let generated = generate_ticket();
        assert_eq!(generated.len(), TICKET_BYTES * 2);
        assert!(generated.chars().all(|ch| ch.is_ascii_hexdigit()));
    }
}
