use alloy_primitives::B256;
use alloy_signer::Signer;
use alloy_signer_gcp::{GcpKeyRingRef, GcpSigner, KeySpecifier};
use gcloud_sdk::{
    google::cloud::kms::v1::key_management_service_client::KeyManagementServiceClient, GoogleApi,
};
use zksync_basic_types::{web3, Address, H256};
use zksync_crypto_primitives::PackedEthSignature;

/// A GCP KMS signer backed by [`alloy_signer_gcp::GcpSigner`].
///
/// Wraps the alloy GCP signer to provide the zksync-specific signature types.
#[derive(Clone)]
pub(crate) struct GcpKmsSigner {
    inner: GcpSigner,
    address: Address,
}

impl std::fmt::Debug for GcpKmsSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcpKmsSigner")
            .field("address", &self.address)
            .finish()
    }
}

/// Raw r, s, v components extracted from an alloy signature.
struct RsvSignature {
    r: H256,
    s: H256,
    v: u8,
}

impl GcpKmsSigner {
    /// Creates a new GCP KMS signer by connecting to KMS and fetching the public key.
    ///
    /// The key must use the `EC_SIGN_SECP256K1_SHA256` algorithm.
    pub(crate) async fn new(resource_name: String) -> anyhow::Result<Self> {
        let (keyring, key_name, key_version) = parse_resource_name(&resource_name)?;

        let client = GoogleApi::from_function(
            KeyManagementServiceClient::new,
            "https://cloudkms.googleapis.com",
            None,
        )
        .await
        .map_err(|e| anyhow::anyhow!("failed to create GCP KMS client: {e}"))?;

        let specifier = KeySpecifier::new(keyring, &key_name, key_version);
        let inner = GcpSigner::new(client, specifier, None)
            .await
            .map_err(|e| anyhow::anyhow!("failed to initialize GCP KMS signer: {e}"))?;

        let address = Address::from_slice(inner.address().as_slice());
        Ok(Self { inner, address })
    }

    pub(crate) fn address(&self) -> Address {
        self.address
    }

    /// Signs a 32-byte hash via GCP KMS, returning the raw r/s/v components.
    async fn sign_rsv(&self, hash: &H256) -> anyhow::Result<RsvSignature> {
        let sig = self
            .inner
            .sign_hash(&B256::from_slice(hash.as_bytes()))
            .await
            .map_err(|e| anyhow::anyhow!("GCP KMS signing failed: {e}"))?;

        let bytes = sig.as_bytes(); // [u8; 65] = r (32) || s (32) || v (1)
        Ok(RsvSignature {
            r: H256::from_slice(&bytes[..32]),
            s: H256::from_slice(&bytes[32..64]),
            v: bytes[64],
        })
    }

    /// Signs a 32-byte hash and returns a `web3::Signature`.
    ///
    /// Pass `Some(chain_id)` for legacy transactions (EIP-155 `v` encoding),
    /// `None` for EIP-2930+ transactions (raw y-parity).
    pub(crate) async fn sign_hash(
        &self,
        hash: &H256,
        chain_id: Option<u64>,
    ) -> anyhow::Result<web3::Signature> {
        let sig = self.sign_rsv(hash).await?;
        let v = match chain_id {
            Some(id) => sig.v as u64 + 35 + id * 2,
            None => sig.v as u64,
        };
        Ok(web3::Signature { r: sig.r, s: sig.s, v })
    }

    /// Signs a 32-byte hash and returns a `PackedEthSignature` (raw y-parity, no chain encoding).
    pub(crate) async fn sign_hash_raw(
        &self,
        hash: &H256,
    ) -> anyhow::Result<PackedEthSignature> {
        let sig = self.sign_rsv(hash).await?;
        Ok(PackedEthSignature::from_rsv(&sig.r, &sig.s, sig.v))
    }
}

/// Parses a full KMS resource name into its components.
///
/// Expected format:
/// `projects/{project}/locations/{location}/keyRings/{ring}/cryptoKeys/{key}/cryptoKeyVersions/{version}`
fn parse_resource_name(resource_name: &str) -> anyhow::Result<(GcpKeyRingRef, String, u64)> {
    let parts: Vec<&str> = resource_name.split('/').collect();
    anyhow::ensure!(
        parts.len() == 10
            && parts[0] == "projects"
            && parts[2] == "locations"
            && parts[4] == "keyRings"
            && parts[6] == "cryptoKeys"
            && parts[8] == "cryptoKeyVersions",
        "invalid KMS resource name: {resource_name}"
    );

    let key_version: u64 = parts[9]
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid key version number: '{}'", parts[9]))?;

    let keyring = GcpKeyRingRef::new(parts[1], parts[3], parts[5]);
    Ok((keyring, parts[7].to_string(), key_version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_resource_name_valid() {
        let resource = "projects/my-project/locations/us-central1/keyRings/my-ring/cryptoKeys/my-key/cryptoKeyVersions/1";
        let (keyring, key_name, version) = parse_resource_name(resource).unwrap();
        assert_eq!(keyring.google_project_id, "my-project");
        assert_eq!(keyring.location, "us-central1");
        assert_eq!(keyring.name, "my-ring");
        assert_eq!(key_name, "my-key");
        assert_eq!(version, 1);
    }

    #[test]
    fn test_parse_resource_name_invalid() {
        assert!(parse_resource_name("invalid/resource/name").is_err());
        assert!(parse_resource_name("").is_err());
        assert!(parse_resource_name(
            "projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/notanumber"
        )
        .is_err());
    }
}
