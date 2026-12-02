use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::EndpointAddr;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NestriTicket {
    pub endpoint_addr: EndpointAddr,
    pub stream_name: String,
}
impl NestriTicket {
    pub fn new(endpoint_addr: EndpointAddr, stream_name: String) -> Self {
        Self {
            endpoint_addr,
            stream_name,
        }
    }

    pub fn decode(ticket: &str) -> Option<Self> {
        let rest = ticket.strip_prefix("nestri:")?;
        let ticket_bytes = URL_SAFE_NO_PAD.decode(rest.as_bytes()).ok()?;
        serde_json::from_slice(&ticket_bytes).ok()
    }
}

impl std::fmt::Display for NestriTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ticket_bytes = serde_json::to_vec(self).unwrap_or_default();
        let ticket_b64 = URL_SAFE_NO_PAD.encode(&ticket_bytes);
        write!(f, "nestri:{}", ticket_b64)
    }
}

impl std::str::FromStr for NestriTicket {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        NestriTicket::decode(s).ok_or_else(|| anyhow::anyhow!("invalid ticket format"))
    }
}
