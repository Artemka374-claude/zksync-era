# ETH Proof Manager — Architecture Reference

This document describes the architecture, internals, and dataflows of the
`eth_proof_manager` component in the zksync-era node. It is intended as a
self-contained reference for any engineer or AI model working on this component.

---

## What This Component Does

The ETH Proof Manager coordinates proof submission to **external proving networks**
(Fermah, Lagrange) via a Proof Manager smart contract on L2. It is the bridge
between ZKsync's internal proof pipeline and those external networks.

Core responsibilities:
1. Submit proof requests for eligible L1 batches to the smart contract.
2. Watch for acknowledgment and proof-completion events from the contract.
3. Verify received FFLONK proofs locally.
4. Submit validation results back on-chain.
5. Fall back to the internal prover cluster on timeouts or proof failures.

---

## Repository Layout

```
core/node/eth_proof_manager/
├── Cargo.toml
├── src/
│   ├── lib.rs                  # EthProofManager entry point; runs watcher + sender concurrently
│   ├── client.rs               # EthProofManagerClient trait + ProofManagerClient impl
│   ├── watcher/
│   │   ├── mod.rs              # EthProofWatcher; polls for on-chain events
│   │   └── events/
│   │       ├── mod.rs          # EventHandler trait
│   │       ├── acknowledged.rs # Handles ProofRequestAcknowledged events
│   │       └── proven.rs       # Handles ProofRequestProven events + FFLONK verification
│   └── sender/
│       ├── mod.rs              # EthProofSender; drives the two submitters
│       ├── proof_request.rs    # Submits new proof requests to the contract
│       └── validation_result.rs# Submits proof validation results to the contract
└── tests/
    ├── mod.rs                  # TestContext setup helpers
    └── fallbacking.rs          # Timeout and invalid-proof fallback scenarios

core/lib/config/src/configs/eth_proof_manager.rs   # EthProofManagerConfig
core/lib/dal/src/eth_proof_manager_dal.rs           # DAL for eth_proof_manager table
core/lib/dal/migrations/20250630105521_add_eth_proof_manager_table.*
```

---

## Key Types

### Top-Level

```rust
// lib.rs
pub struct EthProofManager {
    watcher: EthProofWatcher,
    sender:  EthProofSender,
}
// Runs both concurrently via tokio::select!; first failure terminates both.
```

### Client Abstraction

```rust
// client.rs
#[async_trait]
pub trait EthProofManagerClient {
    async fn get_events_with_retry(...) -> Result<Vec<Log>>;
    async fn submit_proof_request(...) -> Result<H256>;          // returns tx hash
    async fn submit_proof_validation_result(...) -> Result<H256>;
    async fn get_latest_block() -> Result<u64>;
    async fn submitter_balance() -> Result<U256>;
    fn chain_id(&self) -> u64;
    fn contract_address(&self) -> Address;
    fn submitter_address(&self) -> Address;
    // ...
}

pub struct ProofManagerClient { /* concrete ethers-based impl */ }
```

### Watcher

```rust
// watcher/mod.rs
pub struct EthProofWatcher {
    event_handlers: Vec<Box<dyn EventHandler>>,
    // ...
}

// events/mod.rs
#[async_trait]
trait EventHandler {
    fn topic(&self) -> H256;           // event signature for filtering
    async fn handle(&self, log: &Log, pool: &ConnectionPool<Core>) -> Result<()>;
}

// The two concrete handlers:
struct ProofRequestAcknowledgedHandler;   // events/acknowledged.rs
struct ProofRequestProvenHandler;         // events/proven.rs — also runs FFLONK verification
```

### Sender

```rust
// sender/mod.rs
pub struct EthProofSender { /* drives both submitters */ }

// sender/proof_request.rs
struct ProofRequestSubmitter {
    processor: Processor<Locking>,   // from proof_data_handler crate; locks batches
    // ...
}

// sender/validation_result.rs
struct SubmitProofValidationSubmitter { /* sends validation tx */ }
```

### Domain Enums

```rust
pub enum EthProofManagerStatus {
    Unpicked,
    Sent,
    Acknowledged,
    Proven,
    Validated,
    Fallbacked,
}

pub enum ProvingNetwork {
    None     = 0,
    Fermah   = 1,
    Lagrange = 2,
}
```

### On-Chain Event Structs

```rust
struct ProofRequestAcknowledged {
    chain_id:    U256,
    block_number: U256,
    accepted:    bool,
    assigned_to: ProvingNetwork,
}

struct ProofRequestProven {
    chain_id:         U256,
    block_number:     U256,
    proof:            Vec<u8>,
    assigned_to:      ProvingNetwork,
    requested_reward: U256,
}
```

---

## Batch State Machine

```
[batch becomes eligible]
        │
        ▼
   ┌─────────┐
   │ Unpicked│──(picking_timeout elapsed)───────────────────┐
   └────┬────┘                                               │
        │ ProofRequestSubmitter picks up the batch           │
        ▼                                                     │
   ┌──────┐                                                   │
   │ Sent │──(acknowledgment_timeout elapsed)────────────────┤
   └──┬───┘                                                   │
      │ ProofRequestAcknowledged event received               │
      ├─ accepted=false ──────────────────────────────────────┤
      ▼                                                        │
   ┌──────────────┐                                            │
   │ Acknowledged │──(proof_generation_timeout elapsed)────── ┤
   └──────┬───────┘                                            │
          │ ProofRequestProven event received                  │
          │ (FFLONK verification runs here)                    │
          ├─ proof invalid ────────────────────────────────────┤
          ▼                                                     │
      ┌────────┐                                                │
      │ Proven │                                                │
      └───┬────┘                                                │
          │ SubmitProofValidationSubmitter sends tx             │
          ▼                                                     │
      ┌───────────┐                                             │
      │ Validated │  (terminal — success)                       │
      └───────────┘                                             │
                                                                ▼
                                                        ┌────────────┐
                                                        │ Fallbacked │  (terminal — retry
                                                        └────────────┘   via prover_cluster)
```

When a batch transitions to `Fallbacked`, the DAL also sets:
- `proof_generation_details.proving_mode = 'prover_cluster'`
- `proof_generation_details.status = 'unpicked'`

This lets the internal prover cluster pick up the batch seamlessly.

---

## Timeout Values (defaults)

| Timeout                  | Default    | Trigger condition                                        |
|--------------------------|------------|----------------------------------------------------------|
| `picking_timeout`        | 300 s      | Batch stuck in `Unpicked`                                |
| `acknowledgment_timeout` | 150 s      | Batch stuck in `Sent`                                    |
| `proof_generation_timeout` | 4800 s  | Batch stuck in `Acknowledged`                            |

---

## Configuration (`EthProofManagerConfig`)

```rust
l2_chain_id: u64                          // default: 271
http_rpc_url: String                      // default: "http://127.0.0.1:8545"
public_object_store_url: String
object_store: ObjectStoreConfig

// Polling
event_poll_interval: Duration             // default: 10 s
request_sending_interval: Duration        // default: 10 s
event_expiration_blocks: u64              // default: 1000

// Timeouts (see table above)
acknowledgment_timeout: Duration
proof_generation_timeout: Duration
picking_timeout: Duration

// Gas / rewards
default_priority_fee_per_gas: u64         // default: 1_000_000 wei
max_reward: u64                           // default: 4_000_000 (USDC, 6 decimals)
max_acceptable_priority_fee_in_gwei: u64  // default: 100_000_000_000 — panics if exceeded

// Transaction sending
max_tx_sending_attempts: u64              // default: 10
tx_sending_sleep: Duration                // default: 1 s
max_tx_gas: u64                           // default: 1_000_000
tx_receipt_checking_max_attempts: u64     // default: 10
tx_receipt_checking_sleep: Duration       // default: 1 s

// Proof verification
path_to_fflonk_verification_key: String   // path to FFLONK VK JSON; missing = panic at startup
```

---

## Database — `eth_proof_manager` Table

```sql
l1_batch_number                   BIGINT PRIMARY KEY  -- references l1_batches(number)
status                            TEXT                -- EthProofManagerStatus
assigned_to                       TEXT                -- ProvingNetwork or NULL
witness_inputs_url                TEXT                -- blob store URL for proof inputs
proof_validation_result           BOOLEAN             -- true/false/NULL
submit_proof_request_tx_hash      BYTEA
submit_proof_request_tx_sent_at   TIMESTAMP
validated_proof_request_tx_hash   BYTEA
validated_proof_request_tx_sent_at TIMESTAMP
created_at                        TIMESTAMP
updated_at                        TIMESTAMP
```

### DAL Methods (`EthProofManagerDal`)

| Method | Description |
|--------|-------------|
| `insert_batch(batch, url)` | Creates row in `Unpicked` state |
| `mark_batch_as_sent(batch, tx_hash)` | `Unpicked → Sent`; stores tx hash |
| `acknowledge_batch(batch, assigned_to)` | `Sent → Acknowledged`; stores network |
| `mark_batch_as_proven(batch, result, reward)` | `Acknowledged → Proven`; stores validation result |
| `mark_batch_as_validated(batch, tx_hash)` | `Proven → Validated`; stores tx hash |
| `get_batch_to_send()` | Returns oldest `Unpicked` batch |
| `get_batch_to_send_validation_result(max)` | Returns next batch needing on-chain validation result |
| `get_reached_max_attempts_amount(max)` | Count of batches over attempt limit (for metrics) |
| `fallback_batches(ack_t, proving_t, picking_t)` | Bulk timeout-based fallback; also updates `proof_generation_details` |
| `fallback_batch(batch)` | Single-batch immediate fallback |

---

## Component Interactions

```
                          ┌──────────────────────────────────┐
                          │        EthProofManager           │
                          │  ┌───────────┐  ┌─────────────┐  │
          DB (Core pool) ─┼─▶│  Watcher  │  │   Sender    │◀─┼─ GasAdjuster
     Object / PublicStore─┼─▶│           │  │             │  │
    ProofManagerContract ─┼─▶│ event     │  │ proof req   │──┼─▶ Contract
                          │  │ handlers  │  │ submitter   │  │
                          │  └───────────┘  └──────┬──────┘  │
                          │                         │         │
                          │              Processor<Locking>   │
                          └──────────────────────────────────-┘
                                          │
                                          ▼
                               proof_data_handler crate
                               (locks batches, provides
                                proof generation data)

Also touched by eth_tx_manager (eth_sender):
  - Calls fallback_batch() when proof publication fails on L1
  - Calls mark_batch_as_proven(false) when proof is invalid at publication time
```

---

## Gas Price Strategy

```
base_fee      = gas_adjuster.get_base_fee(0) × 2
priority_fee  = max(
    gas_adjuster.get_priority_fee(),
    prev_priority_fee × 1.2 + 1   ← 20% bump per retry for replacement
)
max_fee       = base_fee + priority_fee

Guard: if priority_fee > max_acceptable_priority_fee_in_gwei → panic
```

---

## Event Watching

- Polls a block range on every `event_poll_interval` tick.
- Filters by:
  - **Topic 0**: event ABI signature (computed via `ethabi::long_signature`)
  - **Topic 1**: indexed `chainId` (ensures events belong to this chain)
- If the RPC returns a "too many results" error, the block range is halved and
  retried. Supports error formats from Infura, Alchemy, Reth, and Chainstack.
- Tracks the last processed block in `eth_watcher_dal` to resume after restart.

**Event signatures:**
```
ProofRequestAcknowledged(uint256 chainId, uint256 blockNumber, bool accepted, uint8 assignedTo)
ProofRequestProven(uint256 chainId, uint256 blockNumber, bytes proof, uint8 assignedTo, uint256 requestedReward)
```

---

## FFLONK Proof Verification (`events/proven.rs`)

When `ProofRequestProven` is received:
1. Deserialize raw proof bytes into a FFLONK proof struct.
2. Verify the proof against `FflonkFinalVerificationKey` loaded from disk.
3. Extract aggregation result coordinates: system logs hash, state diff hash,
   bootloader content, events queue state.
4. Fetch L1 batch metadata and protocol version from the database.
5. Cross-check coordinates against on-chain data.
6. If valid → `mark_batch_as_proven(true, reward)`; store proof artifact in blob store.
7. If invalid → `mark_batch_as_proven(false, reward)` → triggers fallback.

Only FFLONK proofs are accepted; PLONK proofs are rejected.

---

## Validation Ordering

Validation results are only submitted for batches whose number is ≤ the
**latest proven batch on L1** (queried via `eth_sender_dal`). This preserves
on-chain ordering consistency with the proof publication sequence.

---

## Metrics

| Metric | Type | Labels |
|--------|------|--------|
| `server_eth_proof_manager_validated_batches` | Counter | `result` |
| `server_eth_proof_manager_proven_batches` | Gauge | `network` |
| `server_eth_proof_manager_acknowledged_batches` | Gauge | `network` |
| `server_eth_proof_manager_fallbacked_batches` | Counter | — |
| `server_eth_proof_manager_reached_max_attempts` | Gauge | `tx_type` |
| `server_eth_proof_manager_submitter_balance` | Gauge (ETH float) | — |
| `server_eth_proof_manager_submitter_address` | Info label | — |
| `server_eth_proof_manager_contract_address` | Info label | — |

Address strings are intentionally `.leak()`-ed at startup to obtain `&'static str`
for metric labels. This is a one-time allocation acceptable for a singleton service.

---

## Node Wiring

The component integrates into the node via the `WiringLayer` / `Task` traits:

**Required inputs at wire-time:**
- `ConnectionPool<Core>` (master pool)
- `ObjectStore` + `PublicObjectStore`
- Gas adjuster config
- Wallet with `eth_proof_manager` signer key
- Contract addresses (from genesis / config)

The `StopReceiver` channel is used for graceful shutdown.

---

## Testing

Tests live in `tests/`:
- `TestContext` in `tests/mod.rs` bootstraps a real DB pool, config, blob store,
  and a `Processor<Locking>` for integration-style tests.
- `tests/fallbacking.rs` covers:
  - Acknowledgment timeout → fallback
  - Proof generation timeout → fallback
  - Picking timeout → fallback
  - Invalid proof → fallback

Tests use real database interactions; there are no mock DB layers.
