//! Issue a one-time code over the installation's private operator socket.

use swage_client::{
    error::ClientError,
    pairing::operator::{OperatorPairings, state_home},
};

/// Print a pairing code from the running gateway for this installation.
pub async fn run() -> Result<(), ClientError> {
    let data_root = swage_config::resolve_root().map_err(|problem| {
        ClientError::OperatorPairing(std::io::Error::other(problem.to_string()))
    })?;
    let store = state_home()
        .and_then(|state| OperatorPairings::open(&state))
        .map_err(ClientError::OperatorPairing)?;
    let issued = store.issue_local_code(&data_root).await?;
    println!("Pairing code: {}", issued.pairing_code);
    println!(
        "Enter it in the pairing prompt before {}.",
        issued.expires_at.format("%H:%M:%S UTC")
    );
    Ok(())
}
