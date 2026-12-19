//! The gateway and its sandboxed commands use the same SSH agent. Only
//! whether it has identities belongs in a turn or a startup notice.

use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use swage_context::orientation::SshAgentStatus;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) fn operator_socket() -> Option<PathBuf> {
    let socket = PathBuf::from(std::env::var_os("SSH_AUTH_SOCK")?);
    std::fs::metadata(&socket)
        .is_ok_and(|metadata| metadata.file_type().is_socket())
        .then_some(socket)
}

pub(crate) async fn status(socket: Option<&Path>) -> SshAgentStatus {
    let Some(socket) = socket else {
        return SshAgentStatus::Unavailable;
    };
    match tokio::time::timeout(Duration::from_millis(500), identities(socket)).await {
        Ok(Ok(true)) => SshAgentStatus::HoldsIdentities,
        Ok(Ok(false)) => SshAgentStatus::Empty,
        _ => SshAgentStatus::Inconclusive,
    }
}

/// SSH_AGENTC_REQUEST_IDENTITIES. Ask only for the list and
/// check its framing. Never render key material or comments, even on error.
async fn identities(socket: &Path) -> std::io::Result<bool> {
    use std::io::ErrorKind::InvalidData;
    const REQUEST_IDENTITIES: u8 = 11;
    const IDENTITIES_ANSWER: u8 = 12;
    let mut stream = tokio::net::UnixStream::connect(socket).await?;
    stream.write_all(&[0, 0, 0, 1, REQUEST_IDENTITIES]).await?;
    let size = stream.read_u32().await?;
    // OpenSSH's maximum agent message size.
    if !(5..=256 * 1024).contains(&size) || stream.read_u8().await? != IDENTITIES_ANSWER {
        return Err(InvalidData.into());
    }
    let count = stream.read_u32().await?;
    let mut remaining = stream.take(u64::from(size - 5));
    for _ in 0..count {
        // A public key blob and its (possibly empty) comment.
        for key in [true, false] {
            let len = u64::from(remaining.read_u32().await?);
            if (key && len == 0) || len > remaining.limit() {
                return Err(InvalidData.into());
            }
            let mut field = (&mut remaining).take(len);
            if tokio::io::copy(&mut field, &mut tokio::io::sink()).await? != len {
                return Err(InvalidData.into());
            }
        }
    }
    if remaining.limit() != 0 {
        return Err(InvalidData.into());
    }
    Ok(count != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn probe(reply: &[u8]) -> SshAgentStatus {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 5];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [0, 0, 0, 1, 11]);
            stream.write_all(reply).await.unwrap();
        };
        tokio::join!(status(Some(&path)), serve).0
    }

    #[tokio::test]
    async fn only_an_empty_list_means_the_agent_has_no_keys() {
        use SshAgentStatus::*;
        assert_eq!(status(None).await, Unavailable);
        assert_eq!(probe(&[0, 0, 0, 5, 12, 0, 0, 0, 0]).await, Empty);
        assert_eq!(
            probe(&[0, 0, 0, 14, 12, 0, 0, 0, 1, 0, 0, 0, 1, 42, 0, 0, 0, 0]).await,
            HoldsIdentities
        );
        for reply in [
            &[0, 0, 0, 1, 5][..],
            &[0, 0, 0, 5, 12, 0, 0, 0, 1],
            &[0, 0, 0, 6, 12, 0, 0, 0, 0],
            &[255; 4],
        ] {
            assert_eq!(probe(reply).await, Inconclusive);
        }
    }

    #[tokio::test]
    async fn a_silent_agent_cannot_hold_up_a_turn_indefinitely() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("silent");
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(3), status(Some(&path)))
            .await
            .unwrap();
        assert_eq!(answer, SshAgentStatus::Inconclusive);
    }
}
