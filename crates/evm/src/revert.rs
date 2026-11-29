use alloy::transports::TransportError;


pub fn reason_from_rpc_error(err: &TransportError) -> String {
    let raw = err.to_string();

    if let Some(start) = raw.find("execution reverted") {
        let tail = &raw[start..];
        let end = tail
            .find('"')
            .or_else(|| tail.find(']'))
            .unwrap_or(tail.len());
        return tail[..end].trim().to_string();
    }

    raw
}
