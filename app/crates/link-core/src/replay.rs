use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
const WINDOW: u64 = 300;
static LOCK: Mutex<()> = Mutex::new(());
pub fn now_seconds() -> Option<u64> { Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs()) }
pub fn new_nonce() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    crate::keys::to_hex(&bytes)
}
pub fn signed_bytes(payload: &str, nonce: &str, timestamp: u64) -> Vec<u8> {
    format!("muse-signed-v2\n{}\n{}\n{}\n{}", timestamp, nonce, payload.len(), payload).into_bytes()
}
pub fn record(dir: &Path, nonce: &str, timestamp: u64) -> io::Result<()> {
    record_at(dir, nonce, timestamp, now_seconds().ok_or_else(|| io::Error::new(io::ErrorKind::Other, "invalid clock"))?)
}
fn record_at(dir: &Path, nonce: &str, timestamp: u64, now: u64) -> io::Result<()> {
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) || timestamp.abs_diff(now) > WINDOW {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid nonce or timestamp"));
    }
    let _guard = LOCK.lock().map_err(|_| io::Error::new(io::ErrorKind::Other, "lock poisoned"))?;
    let dir = dir.join("used-nonces");
    std::fs::create_dir_all(&dir)?;
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        if let Ok(s) = std::fs::read_to_string(entry.path()) {
            if let Ok(expiry) = s.parse::<u64>() {
                if expiry < now { std::fs::remove_file(entry.path())?; }
            }
        }
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join(nonce))?;
    write!(f, "{}", timestamp.saturating_add(WINDOW))?;
    f.sync_all()?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_and_expiry() {
        let dir = std::env::temp_dir().join(format!("muse-replay-test-{}", new_nonce()));
        let nonce = "0123456789abcdef0123456789abcdef";
        assert!(record_at(&dir, nonce, 1000, 1000).is_ok());
        assert!(record_at(&dir, nonce, 1000, 1001).is_err());
        assert!(record_at(&dir, "1123456789abcdef0123456789abcdef", 1000, 1301).is_err());
        assert!(record_at(&dir, nonce, 1301, 1301).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn signed_fields_are_bound() {
        assert_ne!(signed_bytes("x", "a", 1), signed_bytes("x", "a", 2));
        assert_ne!(signed_bytes("x", "a", 1), signed_bytes("x", "b", 1));
        assert_ne!(signed_bytes("x", "a", 1), signed_bytes("y", "a", 1));
    }
}
