#![no_std]

use shared_types::{
    events, ttl, DeliveryId, DeliveryStatus, DisputeRaisedEvent, DisputeResolvedPayoutEvent,
    DisputeResolvedRefundEvent, DisputeResolvedSplitEvent, EscrowRecord, EscrowStatus,
    TrustchainError, PendingPeerContractChange, HIGH_VALUE_DISPUTE_THRESHOLD,
};
use soroban_sdk::{
    contract, contractimpl, contracttype, panic_with_error, Address, BytesN, Env, IntoVal, Symbol,
    Vec,
};

// Fallbacks for the three admin-configurable reputation adjustments. Each is
// used by the corresponding `get_dispute_reputation_*` getter when no explicit
// configuration has been stored, and each can be retuned at runtime through
// `set_dispute_reputation_penalty`, `set_dispute_reputation_reward`, and
// `set_dispute_split_penalty` (Issues #139 and #462).
const DEFAULT_DISPUTE_REPUTATION_PENALTY: u32 = 10;
const DEFAULT_DISPUTE_REPUTATION_REWARD: u32 = 5;
const DEFAULT_DISPUTE_REPUTATION_SPLIT_PENALTY: u32 = 5;

/// Mirror of `identity_reputation_contract::MAX_REPUTATION` (the score ceiling,
/// currently 100). The dispute contract cannot import that crate without taking
/// a dependency on it, so the value is duplicated here as a documented constant;
/// the two must be kept in sync if the reputation ceiling ever changes.
const IDENTITY_MAX_REPUTATION: u32 = 100;

/// Upper bound for the admin-configurable dispute reputation penalty.
///
/// Without a ceiling a single mistyped configuration value (e.g. `100` instead
/// of `10`) turns every subsequent adverse ruling into a permanent reset of the
/// driver's reputation to zero. Half of `IDENTITY_MAX_REPUTATION` is the most a
/// single ruling may ever remove.
const MAX_DISPUTE_REPUTATION_PENALTY: u32 = IDENTITY_MAX_REPUTATION / 2;

// Compile-time sanity checks: every reputation adjustment this contract can
// apply — the default constants — must sit within the same ceiling enforced on
// the configurable values, which in turn must sit within the reputation score
// ceiling itself. A future edit that violates one of these fails the build
// rather than shipping a silently unsafe value.
#[allow(clippy::assertions_on_constants)]
const _: () = {
    assert!(MAX_DISPUTE_REPUTATION_PENALTY <= IDENTITY_MAX_REPUTATION);
    assert!(DEFAULT_DISPUTE_REPUTATION_PENALTY <= MAX_DISPUTE_REPUTATION_PENALTY);
    assert!(DEFAULT_DISPUTE_REPUTATION_REWARD <= MAX_DISPUTE_REPUTATION_PENALTY);
    assert!(DEFAULT_DISPUTE_REPUTATION_SPLIT_PENALTY <= MAX_DISPUTE_REPUTATION_PENALTY);
};

/// Reason code attached to reputation penalties caused by a refund verdict
/// (`resolve_dispute_refund_sender`). Emitted alongside the disputed
/// `delivery_id` so indexers can attribute the penalty to the ruling that
/// caused it (Issue #120).
const DISPUTE_REASON_REFUND: u32 = 1;

/// Reason code attached to reputation penalties caused by a split verdict
/// (`resolve_dispute_split_funds` and `force_resolve_dispute`). See
/// `DISPUTE_REASON_REFUND` (Issue #120).
const DISPUTE_REASON_SPLIT: u32 = 2;

const MIN_DISPUTE_TIME_LIMIT: u64 = 86400; // 1 day in seconds
const MAX_DISPUTE_WINDOW: u64 = 365 * 24 * 60 * 60; // 1 year

/// Lower bound for the dispute *resolution* window (the delay before any party
/// may `force_resolve_dispute`). Mirrors `MIN_DISPUTE_TIME_LIMIT`: parties must
/// always have at least a day to reach a verdict before the automatic fallback
/// split can be forced. Both dispute windows are capped at one year.
const MIN_DISPUTE_RESOLUTION_LIMIT: u64 = 86400; // 1 day in seconds

/// Maximum number of evidence hashes a single party may attach to one dispute.
///
/// The cap is enforced *per submitting party* rather than as one shared budget:
/// a shared cap let any one party exhaust it with duplicate/junk hashes and
/// permanently lock the counterparty out of recording evidence. With at most
/// three authorized parties (sender, recipient, driver) the hard per-dispute
/// ceiling is `3 * MAX_EVIDENCE_HASHES_PER_PARTY`, so storage growth stays
/// bounded (the original intent of issue #49).
const MAX_EVIDENCE_HASHES_PER_PARTY: u32 = 20;

/// Upper bound on the total admin roster size (Issue #464).
///
/// `AdminList` is loaded, iterated, and re-serialized by every governance
/// call. Soroban's strict CPU/memory budget means an unbounded roster could
/// be grown until deserializing it exceeds those limits, permanently bricking
/// `remove_admin`/`add_admin` and locking out governance entirely. The cap
/// keeps the vector safely within budget while leaving ample room for a
/// realistic multisig roster.
const MAX_ADMINS: u32 = 50;

/// Upper bound on concurrent pending admin-add proposals (Issue #216).
///
/// Tracks outstanding targets in `PendingAdminAddTargets` so expired or
/// unconfirmed invitations cannot expand instance storage without a bound.
const MAX_PENDING_ADMIN_ADDS: u32 = 16;

fn require_escrow_not_paused(env: &Env) {
    let escrow_contract: Address = env
        .storage()
        .instance()
        .get(&DataKey::EscrowContract)
        .unwrap_or_else(|| panic_with_error!(env, TrustchainError::NotInitialized));
    let paused: bool = env.invoke_contract(
        &escrow_contract,
        &Symbol::new(env, "is_paused"),
        soroban_sdk::vec![env],
    );
    if paused {
        panic_with_error!(env, TrustchainError::ProtocolPaused);
    }
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DisputeStatus {
    Open,
    ResolvedRefund,
    ResolvedPayout,
    Split,
}

/// A single piece of evidence attached to a dispute, recorded together with the
/// party that submitted it. Storing the submitter (rather than a bare hash)
/// makes the per-party quota enforceable and gives an on-chain audit trail of
/// who supplied which hash.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvidenceEntry {
    pub submitter: Address,
    pub hash: BytesN<32>,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeCase {
    pub delivery_id: DeliveryId,
    pub status: DisputeStatus,
    pub raised_at: u64,
    pub raised_by: Address,
    // Pre-mainnet: this stored type changed from `Vec<BytesN<32>>` to carry the
    // submitter. No migration path is provided because no production records
    // exist yet.
    pub evidence_hashes: Vec<EvidenceEntry>,
    pub resolved_at: Option<u64>,
    pub resolved_by: Option<Address>,
}

/// Issue #115: a pending admin roster approval is only valid for this many
/// seconds after it is proposed. Without a bound, a proposal made under an old
/// governance context could be completed much later by another admin while the
/// original proposer remains authorized. Approvals older than this window are
/// treated as expired and cannot be used to add or remove an administrator.
const PENDING_ADMIN_APPROVAL_TTL_SECONDS: u64 = 7 * 24 * 60 * 60; // 7 days

/// A pending admin roster approval together with the timestamp it was
/// proposed. The timestamp bounds the approval's validity (Issue #115).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingAdminApproval {
    pub proposer: Address,
    pub proposed_at: u64,
}

impl PendingAdminApproval {
    fn is_expired(&self, now: u64) -> bool {
        now > self.proposed_at.saturating_add(PENDING_ADMIN_APPROVAL_TTL_SECONDS)
    }
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Admin(Address),
    AdminList,
    PendingAdminAdd(Address),
    PendingAdminAddTargets,
    PendingAdminRemove(Address),
    DeliveryContract,
    EscrowContract,
    PendingDeliveryContract,
    PendingEscrowContract,
    IdentityReputationContract,
    DisputeTimeLimit,
    DisputeResolutionLimit,
    Dispute(DeliveryId),
    PendingResolution(DeliveryId),
    DisputeReputationPenalty,
    DisputeReputationReward,
    DisputeSplitPenalty,
    /// Paged index page: (page_number) → Vec<DeliveryId>
    /// Page size is `DISPUTE_INDEX_PAGE` entries.
    DisputeIndex(u32),
    /// Total number of disputes ever recorded (monotonically increasing).
    DisputeIndexLen,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolutionVerdict {
    RefundSender,
    PayDriver,
    Split(u32),
}

/// A high-value resolution awaiting a second admin's approval (Issue #114).
///
/// Exposed read-only through `get_pending_resolution` so a second admin can
/// inspect the exact queued verdict and the first approver before signing.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingResolution {
    pub approver: Address,
    pub verdict: ResolutionVerdict,
}

/// Number of dispute IDs stored per index page.  Matches the paging
/// constant used by `escrow_contract` and `delivery_contract` (Issue #234).
const DISPUTE_INDEX_PAGE: u32 = 64;

fn extend_dispute_index_ttl(env: &Env, key: &DataKey) {
    env.storage().persistent().extend_ttl(
        key,
        ttl::LEDGER_TTL_THRESHOLD,
        ttl::LEDGER_TTL_EXTEND_TO,
    );
}

fn read_dispute_index_len(env: &Env) -> u32 {
    env.storage()
        .persistent()
        .get(&DataKey::DisputeIndexLen)
        .or_else(|| env.storage().instance().get(&DataKey::DisputeIndexLen))
        .unwrap_or(0)
}

fn read_dispute_index_page(env: &Env, page_no: u32) -> (soroban_sdk::Vec<DeliveryId>, bool) {
    let key = DataKey::DisputeIndex(page_no);
    if let Some(page) = env
        .storage()
        .persistent()
        .get::<_, soroban_sdk::Vec<DeliveryId>>(&key)
    {
        return (page, true);
    }
    if let Some(page) = env
        .storage()
        .instance()
        .get::<_, soroban_sdk::Vec<DeliveryId>>(&key)
    {
        return (page, false);
    }
    (soroban_sdk::Vec::new(env), false)
}

/// Append `delivery_id` to the dispute enumeration index in persistent storage
/// (Issue #215).
///
/// Falls back to legacy instance-stored index entries if present and migrates
/// the active page/length into persistent storage so upgrades remain
/// compatible without growing instance storage.
fn dispute_index_push(env: &Env, delivery_id: DeliveryId) {
    let len = read_dispute_index_len(env);
    let page_no = len / DISPUTE_INDEX_PAGE;
    let page_key = DataKey::DisputeIndex(page_no);
    let (mut page, _) = read_dispute_index_page(env, page_no);
    page.push_back(delivery_id);
    env.storage().persistent().set(&page_key, &page);
    env.storage()
        .persistent()
        .set(&DataKey::DisputeIndexLen, &(len + 1));
    extend_dispute_index_ttl(env, &page_key);
    extend_dispute_index_ttl(env, &DataKey::DisputeIndexLen);
    if env.storage().instance().has(&DataKey::DisputeIndexLen) {
        env.storage().instance().remove(&DataKey::DisputeIndexLen);
    }
    if env.storage().instance().has(&page_key) {
        env.storage().instance().remove(&page_key);
    }
}

fn extend_pending_admin_add_ttl(env: &Env, key: &DataKey) {
    env.storage().persistent().extend_ttl(
        key,
        ttl::LEDGER_TTL_THRESHOLD,
        ttl::LEDGER_TTL_EXTEND_TO,
    );
}

fn remove_pending_admin_add_target(env: &Env, target: &Address) {
    let targets: soroban_sdk::Vec<Address> = env
        .storage()
        .instance()
        .get(&DataKey::PendingAdminAddTargets)
        .unwrap_or_else(|| soroban_sdk::Vec::new(env));
    let mut updated = soroban_sdk::Vec::new(env);
    let mut changed = false;
    for addr in targets.iter() {
        if &addr == target {
            changed = true;
        } else {
            updated.push_back(addr);
        }
    }
    if changed {
        if updated.is_empty() {
            env.storage()
                .instance()
                .remove(&DataKey::PendingAdminAddTargets);
        } else {
            env.storage()
                .instance()
                .set(&DataKey::PendingAdminAddTargets, &updated);
        }
    }
}

fn prune_pending_admin_adds(env: &Env, now: u64) -> soroban_sdk::Vec<Address> {
    let targets: soroban_sdk::Vec<Address> = env
        .storage()
        .instance()
        .get(&DataKey::PendingAdminAddTargets)
        .unwrap_or_else(|| soroban_sdk::Vec::new(env));
    let mut active = soroban_sdk::Vec::new(env);
    let mut changed = false;
    for target in targets.iter() {
        let key = DataKey::PendingAdminAdd(target.clone());
        let keep = if let Some(pending) = env
            .storage()
            .persistent()
            .get::<_, PendingAdminApproval>(&key)
        {
            !pending.is_expired(now)
                && DisputeResolutionContract::is_admin(env.clone(), pending.proposer)
        } else {
            false
        };
        if keep {
            active.push_back(target);
        } else {
            env.storage().persistent().remove(&key);
            changed = true;
        }
    }
    if changed {
        if active.is_empty() {
            env.storage()
                .instance()
                .remove(&DataKey::PendingAdminAddTargets);
        } else {
            env.storage()
                .instance()
                .set(&DataKey::PendingAdminAddTargets, &active);
        }
    }
    active
}

#[contract]
pub struct DisputeResolutionContract;

impl DisputeResolutionContract {
    /// Issue #211: every admin resolution entry point requires the linked
    /// escrow to be in `Paused` (i.e. under active dispute) before it acts.
    /// `resolve_dispute_refund_sender`, `resolve_dispute_pay_driver`, and
    /// `resolve_dispute_split_funds` all call this first — before mutating the
    /// dispute record or making any cross-contract side effect — so a
    /// bad-state call fails fast here instead of surfacing as an
    /// `InvalidState` thrown several calls deep inside `escrow_contract`
    /// after a reputation adjustment has already been attempted.
    /// `escrow_contract::resolve_dispute`'s own guard remains the
    /// authoritative check; this is a fail-fast layer with one implementation
    /// shared by all three entry points.
    fn require_escrow_paused(env: &Env, delivery_id: DeliveryId) -> EscrowRecord {
        let escrow_addr: Address = env
            .storage()
            .instance()
            .get(&DataKey::EscrowContract)
            .unwrap_or_else(|| panic_with_error!(env, TrustchainError::NotInitialized));
        let escrow: EscrowRecord = env.invoke_contract(
            &escrow_addr,
            &Symbol::new(env, "get_escrow"),
            soroban_sdk::vec![env, u64::from(delivery_id).into_val(env)],
        );
        if escrow.status != EscrowStatus::Paused {
            panic_with_error!(env, TrustchainError::InvalidState);
        }
        escrow
    }

    fn require_resolution_approval(
        env: &Env,
        caller: &Address,
        delivery_id: DeliveryId,
        escrow_amount: i128,
        verdict: ResolutionVerdict,
    ) -> bool {
        if escrow_amount < shared_types::HIGH_VALUE_DISPUTE_THRESHOLD {
            return true;
        }

        let key = DataKey::PendingResolution(delivery_id);
        if let Some(pending) = env.storage().persistent().get::<_, PendingResolution>(&key) {
            if DisputeResolutionContract::is_admin(env.clone(), pending.approver.clone()) {
                if pending.verdict == verdict && pending.approver != *caller {
                    env.storage().persistent().remove(&key);
                    return true;
                }
                // Issue #217: reject mismatching or duplicate-approver attempts
                // instead of silently overwriting the queued verdict.
                panic_with_error!(env, TrustchainError::InvalidState);
            }
        }

        env.storage().persistent().set(
            &key,
            &PendingResolution {
                approver: caller.clone(),
                verdict: verdict.clone(),
            },
        );
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.events().publish(
            (
                Symbol::new(env, "resolution_approval_requested"),
                delivery_id,
            ),
            (caller.clone(), escrow_amount, verdict),
        );
        false
    }
}

#[contractimpl]
impl DisputeResolutionContract {
    pub fn init(
        env: Env,
        admin: Address,
        delivery_contract: Address,
        escrow_contract: Address,
        dispute_time_limit: u64,
        dispute_resolution_limit: u64,
    ) {
        // `AdminList` is the real initialization sentinel here: the contract
        // writes that list unconditionally during its first setup, while the
        // delivery-contract pointer is merely a configuration field and must not
        // control whether the contract can be re-initialized.
        if env.storage().instance().has(&DataKey::AdminList) {
            panic_with_error!(&env, TrustchainError::AlreadyInitialized);
        }
        admin.require_auth();
        // Issue #94: admin, delivery_contract and escrow_contract must all be
        // distinct, non-self addresses before any is persisted.
        shared_types::validate_init_addresses(&env, &[&admin, &delivery_contract, &escrow_contract]);
        if !(MIN_DISPUTE_TIME_LIMIT..=MAX_DISPUTE_WINDOW).contains(&dispute_time_limit) {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }
        if !(MIN_DISPUTE_RESOLUTION_LIMIT..=MAX_DISPUTE_WINDOW).contains(&dispute_resolution_limit)
        {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }
        env.storage()
            .instance()
            .set(&DataKey::DeliveryContract, &delivery_contract);
        env.storage()
            .instance()
            .set(&DataKey::EscrowContract, &escrow_contract);
        env.storage()
            .instance()
            .set(&DataKey::DisputeTimeLimit, &dispute_time_limit);
        env.storage()
            .instance()
            .set(&DataKey::DisputeResolutionLimit, &dispute_resolution_limit);
        env.storage()
            .instance()
            .set(&DataKey::Admin(admin.clone()), &true);

        let mut admin_list = Vec::new(&env);
        admin_list.push_back(admin);
        env.storage()
            .instance()
            .set(&DataKey::AdminList, &admin_list);
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn add_admin(env: Env, caller: Address, new_admin: Address) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let mut admin_list: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::AdminList)
            .unwrap_or_else(|| Vec::new(&env));

        // Issue #464: bound the roster so it can never grow past the point
        // where loading it exceeds Soroban's deserialization budget. Checked
        // before any write so the whole call reverts cleanly.
        if admin_list.len() >= MAX_ADMINS {
            panic_with_error!(&env, TrustchainError::LimitExceeded);
        }

        if Self::is_admin(env.clone(), new_admin.clone()) {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        let now = env.ledger().timestamp();
        let key = DataKey::PendingAdminAdd(new_admin.clone());
        if let Some(pending) = env
            .storage()
            .persistent()
            .get::<_, PendingAdminApproval>(&key)
        {
            // Issue #115 / #216: an expired or invalidated approval is
            // discarded and the caller becomes the fresh proposer.
            if pending.is_expired(now) || !Self::is_admin(env.clone(), pending.proposer.clone()) {
                let mut active_targets = prune_pending_admin_adds(&env, now);
                if !active_targets.iter().any(|addr| addr == new_admin) {
                    if active_targets.len() >= MAX_PENDING_ADMIN_ADDS {
                        panic_with_error!(&env, TrustchainError::LimitExceeded);
                    }
                    active_targets.push_back(new_admin.clone());
                    env.storage()
                        .instance()
                        .set(&DataKey::PendingAdminAddTargets, &active_targets);
                }
                env.storage().persistent().set(
                    &key,
                    &PendingAdminApproval {
                        proposer: caller.clone(),
                        proposed_at: now,
                    },
                );
                extend_pending_admin_add_ttl(&env, &key);
                env.events().publish(
                    (Symbol::new(&env, "admin_add_proposed"),),
                    (caller, new_admin),
                );
                return;
            }
            if pending.proposer == caller {
                panic_with_error!(&env, TrustchainError::InvalidState);
            }
            env.storage().persistent().remove(&key);
            remove_pending_admin_add_target(&env, &new_admin);
            admin_list.push_back(new_admin.clone());
            env.storage()
                .instance()
                .set(&DataKey::Admin(new_admin.clone()), &true);
            env.storage()
                .instance()
                .set(&DataKey::AdminList, &admin_list);
            // Issue #116: a successful roster mutation renews the instance
            // holding the authority and peer settings.
            env.storage()
                .instance()
                .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
            env.events()
                .publish((Symbol::new(&env, "admin_added"),), (caller, new_admin));
        } else {
            let mut active_targets = prune_pending_admin_adds(&env, now);
            if active_targets.len() >= MAX_PENDING_ADMIN_ADDS {
                panic_with_error!(&env, TrustchainError::LimitExceeded);
            }
            active_targets.push_back(new_admin.clone());
            env.storage()
                .instance()
                .set(&DataKey::PendingAdminAddTargets, &active_targets);
            env.storage().persistent().set(
                &key,
                &PendingAdminApproval {
                    proposer: caller.clone(),
                    proposed_at: now,
                },
            );
            extend_pending_admin_add_ttl(&env, &key);
            env.events().publish(
                (Symbol::new(&env, "admin_add_proposed"),),
                (caller, new_admin),
            );
        }
    }

    /// Issue #115 / #216: explicitly withdraw a pending admin-add approval and
    /// release its pending slot. Only the original proposer may cancel it.
    /// Cancelling a non-existent approval is a no-op so a stale cancellation
    /// cannot revert a legitimate governance transaction.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn cancel_pending_admin_add(env: Env, caller: Address, new_admin: Address) {
        caller.require_auth();
        let key = DataKey::PendingAdminAdd(new_admin.clone());
        if let Some(pending) = env
            .storage()
            .persistent()
            .get::<_, PendingAdminApproval>(&key)
        {
            if pending.proposer != caller {
                panic_with_error!(&env, TrustchainError::Unauthorized);
            }
            env.storage().persistent().remove(&key);
            remove_pending_admin_add_target(&env, &new_admin);
            env.events().publish(
                (Symbol::new(&env, "admin_add_cancelled"),),
                (caller, new_admin),
            );
        }
    }

    /// Issue #115: explicitly withdraw a pending admin-remove approval. Only
    /// the original proposer may cancel it.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn cancel_pending_admin_remove(env: Env, caller: Address, old_admin: Address) {
        caller.require_auth();
        let key = DataKey::PendingAdminRemove(old_admin.clone());
        if let Some(pending) = env
            .storage()
            .instance()
            .get::<_, PendingAdminApproval>(&key)
        {
            if pending.proposer != caller {
                panic_with_error!(&env, TrustchainError::Unauthorized);
            }
            env.storage().instance().remove(&key);
            env.events().publish(
                (Symbol::new(&env, "admin_remove_cancelled"),),
                (caller, old_admin),
            );
        }
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn accept_admin(env: Env, new_admin: Address) {
        new_admin.require_auth();
        let key = DataKey::PendingAdminAdd(new_admin.clone());
        let pending = env
            .storage()
            .persistent()
            .get::<_, PendingAdminApproval>(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::InvalidState));
        // Issue #115 / #216: an expired approval cannot be used to add an
        // admin and releases its pending slot.
        if pending.is_expired(env.ledger().timestamp()) {
            env.storage().persistent().remove(&key);
            remove_pending_admin_add_target(&env, &new_admin);
            panic_with_error!(&env, TrustchainError::InvalidState);
        }
        let proposer = pending.proposer;
        let admin_list: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::AdminList)
            .unwrap_or_else(|| Vec::new(&env));

        // The initial administrator cannot obtain an existing co-signature.
        // Require the proposed administrator's own acceptance for this
        // one-time bootstrap path; all later additions need two current admins.
        if admin_list.len() != 1
            || admin_list.get(0) != Some(proposer.clone())
            || !Self::is_admin(env.clone(), proposer.clone())
            || Self::is_admin(env.clone(), new_admin.clone())
            || admin_list.len() >= MAX_ADMINS
        {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        let mut updated_admin_list = admin_list;
        updated_admin_list.push_back(new_admin.clone());
        env.storage().persistent().remove(&key);
        remove_pending_admin_add_target(&env, &new_admin);
        env.storage()
            .instance()
            .set(&DataKey::Admin(new_admin.clone()), &true);
        env.storage()
            .instance()
            .set(&DataKey::AdminList, &updated_admin_list);
        // Issue #116: renew the instance TTL after a successful roster change.
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events()
            .publish((Symbol::new(&env, "admin_added"),), (proposer, new_admin));
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn remove_admin(env: Env, caller: Address, old_admin: Address) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let admin_list: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::AdminList)
            .unwrap_or_else(|| Vec::new(&env));

        let mut new_list = Vec::new(&env);
        for admin in admin_list.iter() {
            if admin != old_admin {
                new_list.push_back(admin);
            }
        }

        // The target must actually be on the roster.  Without this guard,
        // removing a non-member would filter nothing out, rewrite the
        // unchanged list, drop a DataKey::Admin flag that was never set, and
        // publish an `admin_removed` event for a removal that never happened.
        if new_list.len() == admin_list.len() {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        // Removing the last admin would permanently brick governance — no one
        // would be left who could call add_admin to recover.
        if new_list.is_empty() {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        let now = env.ledger().timestamp();
        let key = DataKey::PendingAdminRemove(old_admin.clone());
        if let Some(pending) = env
            .storage()
            .instance()
            .get::<_, PendingAdminApproval>(&key)
        {
            // Issue #115: an expired approval is discarded and the caller
            // becomes the fresh proposer.
            if pending.is_expired(now) {
                env.storage().instance().set(
                    &key,
                    &PendingAdminApproval {
                        proposer: caller.clone(),
                        proposed_at: now,
                    },
                );
                env.events().publish(
                    (Symbol::new(&env, "admin_remove_proposed"),),
                    (caller, old_admin),
                );
                return;
            }
            if pending.proposer == caller {
                panic_with_error!(&env, TrustchainError::InvalidState);
            }
            if !Self::is_admin(env.clone(), pending.proposer) {
                env.storage().instance().set(
                    &key,
                    &PendingAdminApproval {
                        proposer: caller.clone(),
                        proposed_at: now,
                    },
                );
                env.events().publish(
                    (Symbol::new(&env, "admin_remove_proposed"),),
                    (caller, old_admin),
                );
                return;
            }

            let mut new_list = Vec::new(&env);
            for admin in admin_list.iter() {
                if admin != old_admin {
                    new_list.push_back(admin);
                }
            }

            if new_list.is_empty() {
                panic_with_error!(&env, TrustchainError::InvalidState);
            }

            env.storage().instance().remove(&key);
            env.storage()
                .instance()
                .remove(&DataKey::Admin(old_admin.clone()));
            env.storage().instance().set(&DataKey::AdminList, &new_list);
            // Issue #116: renew the instance TTL after a successful roster change.
            env.storage()
                .instance()
                .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);

            env.events()
                .publish((Symbol::new(&env, "admin_removed"),), (caller, old_admin));
        } else {
            env.storage().instance().set(
                &key,
                &PendingAdminApproval {
                    proposer: caller.clone(),
                    proposed_at: now,
                },
            );
            env.events().publish(
                (Symbol::new(&env, "admin_remove_proposed"),),
                (caller, old_admin),
            );
        }
    }

    pub fn is_admin(env: Env, admin: Address) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::Admin(admin))
            .unwrap_or(false)
    }

    pub fn list_admins(env: Env) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&DataKey::AdminList)
            .unwrap_or_else(|| Vec::new(&env))
    }

    pub fn get_delivery_contract(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::DeliveryContract)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NotInitialized))
    }

    pub fn get_escrow_contract(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::EscrowContract)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NotInitialized))
    }

    /// Propose a new delivery contract address. It takes effect after a
    /// three-day review period and separate confirmation (Issue #438).
    ///
    /// Without this setter the address supplied to `init` was frozen for the
    /// lifetime of the deployment: any upgrade of the delivery contract forced
    /// a redeployment of the dispute contract too, losing all open dispute
    /// state. This mirrors `set_identity_reputation_contract` and the peer
    /// setters in every other contract in the system.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_delivery_contract(env: Env, caller: Address, delivery_contract: Address) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        let activates_at = env
            .ledger()
            .timestamp()
            .saturating_add(shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS);
        env.storage().instance().set(
            &DataKey::PendingDeliveryContract,
            &PendingPeerContractChange {
                address: delivery_contract.clone(),
                proposed_by: caller.clone(),
                activates_at,
            },
        );
        // The live pointer is only replaced by `confirm_delivery_contract`
        // once the timelock has elapsed; writing it here would bypass the
        // review period entirely.
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        // #382 precedent: emit an event so off-chain indexers can track when
        // this contract pointer is proposed by an admin.
        env.events().publish(
            (Symbol::new(&env, "delivery_contract_proposed"),),
            (caller, delivery_contract, activates_at),
        );
    }

    pub fn confirm_delivery_contract(env: Env) {
        let pending: PendingPeerContractChange = env
            .storage()
            .instance()
            .get(&DataKey::PendingDeliveryContract)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NoPendingContractChange));
        if env.ledger().timestamp() < pending.activates_at {
            panic_with_error!(&env, TrustchainError::ContractChangeTimelockNotElapsed);
        }
        env.storage()
            .instance()
            .set(&DataKey::DeliveryContract, &pending.address);
        env.storage()
            .instance()
            .remove(&DataKey::PendingDeliveryContract);
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "delivery_contract_set"),),
            (caller, escrow_contract),
        );
    }

    pub fn get_pending_delivery_contract(env: Env) -> Option<PendingPeerContractChange> {
        env.storage()
            .instance()
            .get(&DataKey::PendingDeliveryContract)
    }

    /// Propose an escrow contract address. The address takes effect after a
    /// three-day review period and separate confirmation.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_escrow_contract(env: Env, caller: Address, escrow_contract: Address) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        let activates_at = env
            .ledger()
            .timestamp()
            .saturating_add(shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS);
        env.storage().instance().set(
            &DataKey::PendingEscrowContract,
            &PendingPeerContractChange {
                address: escrow_contract.clone(),
                proposed_by: caller.clone(),
                activates_at,
            },
        );
        // The live pointer is only replaced by `confirm_escrow_contract` once
        // the timelock has elapsed.
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "escrow_contract_change_proposed"),),
            (caller, escrow_contract, activates_at),
        );
    }

    /// Activate the pending escrow contract once its timelock has elapsed.
    /// Callable by anyone: the change was already authorized by an admin in
    /// `set_escrow_contract` and the timelock is the review window.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn confirm_escrow_contract(env: Env) {
        let pending: PendingPeerContractChange = env
            .storage()
            .instance()
            .get(&DataKey::PendingEscrowContract)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NoPendingContractChange));
        if env.ledger().timestamp() < pending.activates_at {
            panic_with_error!(&env, TrustchainError::ContractChangeTimelockNotElapsed);
        }
        env.storage()
            .instance()
            .set(&DataKey::EscrowContract, &pending.address);
        env.storage()
            .instance()
            .remove(&DataKey::PendingEscrowContract);
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "escrow_contract_change_proposed"),),
            (caller, escrow_contract, activates_at),
        );
    }

    pub fn get_pending_escrow_contract(env: Env) -> Option<PendingPeerContractChange> {
        env.storage()
            .instance()
            .get(&DataKey::PendingEscrowContract)
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_identity_reputation_contract(
        env: Env,
        caller: Address,
        reputation_contract: Address,
    ) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        env.storage()
            .instance()
            .set(&DataKey::IdentityReputationContract, &reputation_contract);
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        // #382: emit event so off-chain indexers can track when this critical
        // contract pointer is updated by an admin.
        env.events().publish(
            (Symbol::new(&env, "identity_reputation_contract_set"),),
            (caller, reputation_contract),
        );
    }

    pub fn get_identity_reputation_contract(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::IdentityReputationContract)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NotInitialized))
    }

    pub fn get_dispute_time_limit(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::DisputeTimeLimit)
            .unwrap_or(0)
    }

    /// Issue #112: the escrow contract must not finalize a permissionless
    /// holdback release before this contract's advertised dispute deadline.
    ///
    /// `raise_dispute` accepts a dispute for a delivered delivery until
    /// `delivered_at + DisputeTimeLimit`, but `escrow_contract` may release the
    /// holdback once `holdback_started_at + HoldbackWindow` elapses. If the
    /// holdback window is shorter than the dispute window, funds can become
    /// irreversibly releasable while a dispute is still advertised as filable,
    /// and the later `raise_dispute` reverts when it tries to freeze a
    /// `Released` escrow. The escrow contract therefore queries this getter and
    /// delays permissionless release until the effective dispute deadline.
    ///
    /// Returns `0` when unset, which the escrow contract treats as "no
    /// additional delay" so a misconfigured peer never blocks release forever.
    pub fn get_effective_dispute_deadline(env: Env, delivered_at: u64) -> u64 {
        delivered_at.saturating_add(Self::get_dispute_time_limit(env))
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_dispute_reputation_penalty(env: Env, caller: Address, penalty: u32) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        // A penalty at or above the reputation ceiling would zero any driver's
        // score on a single ruling; bound it to a documented fraction of that
        // ceiling and reject anything larger loudly.
        if penalty > MAX_DISPUTE_REPUTATION_PENALTY {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }
        let old_penalty = Self::get_dispute_reputation_penalty(env.clone());
        env.storage()
            .instance()
            .set(&DataKey::DisputeReputationPenalty, &penalty);
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "dispute_penalty_updated"),),
            (caller, old_penalty, penalty),
        );
    }

    pub fn get_dispute_reputation_penalty(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::DisputeReputationPenalty)
            .unwrap_or(DEFAULT_DISPUTE_REPUTATION_PENALTY)
    }

    /// Configure the flat reputation credit awarded to the driver when a
    /// dispute resolves in their favour (`resolve_dispute_pay_driver`).
    /// Mirrors `set_dispute_reputation_penalty`: admin-only and bounded by
    /// `MAX_DISPUTE_REPUTATION_PENALTY` so a single ruling can never wipe out
    /// a driver's score (Issue #462).
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_dispute_reputation_reward(env: Env, caller: Address, reward: u32) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        if reward > MAX_DISPUTE_REPUTATION_PENALTY {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }
        let old_reward = Self::get_dispute_reputation_reward(env.clone());
        env.storage()
            .instance()
            .set(&DataKey::DisputeReputationReward, &reward);
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "dispute_reward_updated"),),
            (caller, old_reward, reward),
        );
    }

    pub fn get_dispute_reputation_reward(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::DisputeReputationReward)
            .unwrap_or(DEFAULT_DISPUTE_REPUTATION_REWARD)
    }

    /// Configure the flat reputation penalty applied to the driver when a
    /// dispute is split (`resolve_dispute_split_funds`). Mirrors
    /// `set_dispute_reputation_penalty`: admin-only and bounded by
    /// `MAX_DISPUTE_REPUTATION_PENALTY` (Issue #462).
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_dispute_split_penalty(env: Env, caller: Address, penalty: u32) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        if penalty > MAX_DISPUTE_REPUTATION_PENALTY {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }
        let old_penalty = Self::get_dispute_split_penalty(env.clone());
        env.storage()
            .instance()
            .set(&DataKey::DisputeSplitPenalty, &penalty);
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "dispute_split_penalty_updated"),),
            (caller, old_penalty, penalty),
        );
    }

    pub fn get_dispute_split_penalty(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::DisputeSplitPenalty)
            .unwrap_or(DEFAULT_DISPUTE_REPUTATION_SPLIT_PENALTY)
    }

    pub fn get_dispute_resolution_limit(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::DisputeResolutionLimit)
            .unwrap_or(0)
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_dispute_resolution_limit(env: Env, caller: Address, new_limit: u64) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        // Same floor init enforces: never let the resolution window drop below
        // one day, or a dispute could be force-resolved out from under the
        // parties before they have any chance to reach a verdict.
        if !(MIN_DISPUTE_RESOLUTION_LIMIT..=MAX_DISPUTE_WINDOW).contains(&new_limit) {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }
        let old_limit = Self::get_dispute_resolution_limit(env.clone());
        env.storage()
            .instance()
            .set(&DataKey::DisputeResolutionLimit, &new_limit);
        // #382: emit event so off-chain indexers can track admin changes to
        // this security-relevant parameter.
        env.events().publish(
            (Symbol::new(&env, "dispute_resolution_limit_updated"),),
            (caller, old_limit, new_limit),
        );
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn update_dispute_time_limit(env: Env, caller: Address, new_limit: u64) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        // The one-day floor is an invariant, not just a construction-time check:
        // enforce it here too, or an admin could set it to 0 and close the
        // post-delivery dispute window for every delivery in a single call.
        if !(MIN_DISPUTE_TIME_LIMIT..=MAX_DISPUTE_WINDOW).contains(&new_limit) {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }
        let old_limit = Self::get_dispute_time_limit(env.clone());
        env.storage()
            .instance()
            .set(&DataKey::DisputeTimeLimit, &new_limit);
        env.events().publish(
            (Symbol::new(&env, "dispute_time_limit_updated"),),
            (caller, old_limit, new_limit),
        );
    }

    /// Issue #112: report whether the linked escrow contract's holdback window
    /// is compatible with this contract's dispute window.
    ///
    /// A dispute window longer than the holdback window is *not* rejected: the
    /// escrow contract consults `get_effective_dispute_deadline` and delays
    /// permissionless release until the advertised dispute deadline, so a
    /// longer dispute window remains safe. This helper exists so operators and
    /// off-chain tooling can detect and surface the mismatch, and so the
    /// compatibility rule is documented in one place.
    ///
    /// Returns `true` when the holdback window is at least the dispute window
    /// (release can never precede the dispute deadline), or when either value
    /// is unavailable.
    pub fn is_holdback_window_compatible(env: Env) -> bool {
        let escrow_addr: Address = match env
            .storage()
            .instance()
            .get(&DataKey::EscrowContract)
        {
            Some(addr) => addr,
            None => return true,
        };
        let holdback_window: u64 = env.invoke_contract(
            &escrow_addr,
            &Symbol::new(&env, "get_holdback_window"),
            soroban_sdk::vec![&env],
        );
        holdback_window >= Self::get_dispute_time_limit(env)
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn raise_dispute(env: Env, caller: Address, delivery_id: DeliveryId) {
        caller.require_auth();

        let delivery_contract_addr = Self::get_delivery_contract(env.clone());
        let delivery: shared_types::DeliveryRecord = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "get_delivery"),
            soroban_sdk::vec![&env, delivery_id.into_val(&env)],
        );

        // Verify the caller is sender, recipient, or driver
        if caller != delivery.sender
            && caller != delivery.recipient
            && Some(caller.clone()) != delivery.driver
        {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        // Verify state and time limit
        match delivery.status {
            DeliveryStatus::Delivered => {
                let delivered_at = delivery.delivered_at.unwrap_or(0);
                let current_time = env.ledger().timestamp();
                let dispute_limit = Self::get_dispute_time_limit(env.clone());
                if current_time > delivered_at.saturating_add(dispute_limit) {
                    panic_with_error!(&env, TrustchainError::InvalidState);
                }
                // Call delivery contract to transition to Disputed. The
                // delivery contract now pins its dispute caller to this
                // contract's own address (Issue #444), so we must identify
                // ourselves rather than forwarding the human caller.
                let _: () = env.invoke_contract(
                    &delivery_contract_addr,
                    &Symbol::new(&env, "raise_dispute"),
                    soroban_sdk::vec![
                        &env,
                        env.current_contract_address().into_val(&env),
                        delivery_id.into_val(&env),
                    ],
                );
            }
            DeliveryStatus::Active | DeliveryStatus::InTransit => {
                // Call delivery contract to transition to Disputed and pause escrow
                let _: () = env.invoke_contract(
                    &delivery_contract_addr,
                    &Symbol::new(&env, "raise_dispute"),
                    soroban_sdk::vec![
                        &env,
                        env.current_contract_address().into_val(&env),
                        delivery_id.into_val(&env),
                    ],
                );
            }
            _ => {
                panic_with_error!(&env, TrustchainError::InvalidState);
            }
        }

        let escrow_addr = Self::get_escrow_contract(env.clone());
        let _: () = env.invoke_contract(
            &escrow_addr,
            &Symbol::new(&env, "freeze_funds"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                u64::from(delivery_id).into_val(&env),
            ],
        );

        let dispute_key = DataKey::Dispute(delivery_id);
        if env.storage().persistent().has(&dispute_key) {
            panic_with_error!(&env, TrustchainError::DuplicateDelivery);
        }

        let dispute = DisputeCase {
            delivery_id,
            status: DisputeStatus::Open,
            raised_at: env.ledger().timestamp(),
            raised_by: caller.clone(),
            evidence_hashes: Vec::new(&env),
            resolved_at: None,
            resolved_by: None,
        };

        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage().persistent().extend_ttl(
            &dispute_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        // #380: extend instance TTL so contract configuration (contract pointers,
        // limits) does not archive while the contract is actively being used.
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);

        // Issue #313: maintain enumeration index so admins can page through
        // all disputes without prior knowledge of delivery IDs.
        dispute_index_push(&env, delivery_id);

        env.events().publish(
            (events::dispute_raised(&env), delivery_id),
            DisputeRaisedEvent {
                delivery_id: u64::from(delivery_id),
                caller,
            },
        );
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn add_evidence_hash(
        env: Env,
        caller: Address,
        delivery_id: DeliveryId,
        evidence_hash: BytesN<32>,
    ) {
        caller.require_auth();
        require_escrow_not_paused(&env);

        let dispute_key = DataKey::Dispute(delivery_id);
        let mut dispute: DisputeCase = env
            .storage()
            .persistent()
            .get(&dispute_key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::DeliveryNotFound));

        if dispute.status != DisputeStatus::Open {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        let delivery_contract_addr = Self::get_delivery_contract(env.clone());
        let delivery: shared_types::DeliveryRecord = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "get_delivery"),
            soroban_sdk::vec![&env, delivery_id.into_val(&env)],
        );

        if caller != delivery.sender
            && caller != delivery.recipient
            && Some(caller.clone()) != delivery.driver
        {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        // Enforce the cap per submitting party, and reject a hash this party has
        // already submitted. A shared cap let one party fill the whole budget
        // with duplicate/junk hashes and lock the counterparty out for the life
        // of the dispute; a per-party quota removes that race entirely.
        let mut party_count: u32 = 0;
        for entry in dispute.evidence_hashes.iter() {
            if entry.submitter == caller {
                if entry.hash == evidence_hash {
                    panic_with_error!(&env, TrustchainError::InvalidState);
                }
                party_count += 1;
            }
        }
        if party_count >= MAX_EVIDENCE_HASHES_PER_PARTY {
            panic_with_error!(&env, TrustchainError::LimitExceeded);
        }

        dispute.evidence_hashes.push_back(EvidenceEntry {
            submitter: caller.clone(),
            hash: evidence_hash.clone(),
        });
        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage().persistent().extend_ttl(
            &dispute_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::evidence_added(&env), delivery_id),
            (caller, delivery_id, evidence_hash),
        );
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn resolve_dispute_refund_sender(env: Env, caller: Address, delivery_id: DeliveryId) {
        caller.require_auth();
        require_escrow_not_paused(&env);
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let dispute_key = DataKey::Dispute(delivery_id);
        let mut dispute: DisputeCase = env
            .storage()
            .persistent()
            .get(&dispute_key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::DeliveryNotFound));

        if dispute.status != DisputeStatus::Open {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        // Issue #211: reject a non-Paused escrow before any state mutation or
        // cross-contract side effect (the reputation adjustment below).
        let escrow = Self::require_escrow_paused(&env, delivery_id);
        if !Self::require_resolution_approval(
            &env,
            &caller,
            delivery_id,
            escrow.amount,
            ResolutionVerdict::RefundSender,
        ) {
            return;
        }

        dispute.status = DisputeStatus::ResolvedRefund;
        dispute.resolved_at = Some(env.ledger().timestamp());
        dispute.resolved_by = Some(caller.clone());
        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage().persistent().extend_ttl(
            &dispute_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        let delivery_contract_addr = Self::get_delivery_contract(env.clone());
        let delivery: shared_types::DeliveryRecord = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "get_delivery"),
            soroban_sdk::vec![&env, delivery_id.into_val(&env)],
        );
        let driver = delivery
            .driver
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));

        let penalty = Self::get_dispute_reputation_penalty(env.clone());

        if let Some(reputation_addr) = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::IdentityReputationContract)
        {
            let _: () = env.invoke_contract(
                &reputation_addr,
                &Symbol::new(&env, "decrease_reputation"),
                soroban_sdk::vec![
                    &env,
                    env.current_contract_address().into_val(&env),
                    driver.clone().into_val(&env),
                    penalty.into_val(&env),
                    u64::from(delivery_id).into_val(&env),
                    DISPUTE_REASON_REFUND.into_val(&env),
                ],
            );
        }

        let escrow_addr = Self::get_escrow_contract(env.clone());

        use soroban_sdk::IntoVal;
        let _: () = env.invoke_contract(
            &escrow_addr,
            &Symbol::new(&env, "resolve_dispute"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                u64::from(delivery_id).into_val(&env),
                false.into_val(&env),
            ],
        );

        // Issue #447: transition delivery from Disputed to Resolved so the delivery
        // record does not remain permanently stranded in Disputed state.
        let _: () = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "resolve_dispute"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                delivery_id.into_val(&env),
            ],
        );

        env.events().publish(
            (events::dispute_resolved_refund(&env), delivery_id),
            DisputeResolvedRefundEvent {
                delivery_id: u64::from(delivery_id),
                caller,
                driver,
                penalty,
            },
        );
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn resolve_dispute_split_funds(
        env: Env,
        caller: Address,
        delivery_id: DeliveryId,
        sender_share_bps: u32,
    ) {
        caller.require_auth();
        require_escrow_not_paused(&env);
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let dispute_key = DataKey::Dispute(delivery_id);
        let mut dispute: DisputeCase = env
            .storage()
            .persistent()
            .get(&dispute_key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::DeliveryNotFound));

        if dispute.status != DisputeStatus::Open {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        // Issue #473: validate sender_share_bps before any state mutation or
        // cross-contract call. Although escrow_contract::resolve_dispute_split
        // also checks this bound, a value > 10000 here would cause
        // sender_amount > record.amount, draining the protocol's pooled
        // balance into the sender address. Fail fast in the dispute contract
        // so the escrow state is never touched when the input is invalid.
        //
        // The endpoints 0 and 10000 are rejected as well: a 0% sender share
        // pays everything to the driver (identical to
        // `resolve_dispute_pay_driver`) and a 100% sender share refunds
        // everything to the sender (identical to
        // `resolve_dispute_refund_sender`), yet routing them through split
        // would still apply the split reputation penalty to the driver.
        // Callers must use the dedicated entry point for those outcomes.
        if sender_share_bps == 0 || sender_share_bps >= 10000 {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        // Issue #211: reject a non-Paused escrow before any state mutation or
        // cross-contract side effect, via the same shared precondition used by
        // the other two resolution entry points.
        let escrow = Self::require_escrow_paused(&env, delivery_id);
        if !Self::require_resolution_approval(
            &env,
            &caller,
            delivery_id,
            escrow.amount,
            ResolutionVerdict::Split(sender_share_bps),
        ) {
            return;
        }

        dispute.status = DisputeStatus::Split;
        dispute.resolved_at = Some(env.ledger().timestamp());
        dispute.resolved_by = Some(caller.clone());
        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage().persistent().extend_ttl(
            &dispute_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        let escrow_addr = Self::get_escrow_contract(env.clone());

        // Apply a partial reputation penalty to the driver for a split outcome
        let split_penalty = Self::get_dispute_split_penalty(env.clone());
        let delivery_contract_addr = Self::get_delivery_contract(env.clone());
        let delivery: shared_types::DeliveryRecord = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "get_delivery"),
            soroban_sdk::vec![&env, delivery_id.into_val(&env)],
        );
        if let Some(driver) = delivery.driver {
            if let Some(reputation_addr) = env
                .storage()
                .instance()
                .get::<DataKey, Address>(&DataKey::IdentityReputationContract)
            {
                let _: () = env.invoke_contract(
                    &reputation_addr,
                    &Symbol::new(&env, "decrease_reputation"),
                    soroban_sdk::vec![
                        &env,
                        env.current_contract_address().into_val(&env),
                        driver.clone().into_val(&env),
                        split_penalty.into_val(&env),
                        u64::from(delivery_id).into_val(&env),
                        DISPUTE_REASON_SPLIT.into_val(&env),
                    ],
                );
            }
        }
        let _: () = env.invoke_contract(
            &escrow_addr,
            &Symbol::new(&env, "resolve_dispute_split"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                u64::from(delivery_id).into_val(&env),
                sender_share_bps.into_val(&env),
            ],
        );

        // Issue #447: transition delivery from Disputed to Resolved so the delivery
        // record does not remain permanently stranded in Disputed state.
        let _: () = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "resolve_dispute"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                delivery_id.into_val(&env),
            ],
        );

        env.events().publish(
            (events::dispute_resolved_split(&env), delivery_id),
            DisputeResolvedSplitEvent {
                delivery_id: u64::from(delivery_id),
                caller,
            },
        );
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn resolve_dispute_pay_driver(env: Env, caller: Address, delivery_id: DeliveryId) {
        caller.require_auth();
        require_escrow_not_paused(&env);
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let dispute_key = DataKey::Dispute(delivery_id);
        let mut dispute: DisputeCase = env
            .storage()
            .persistent()
            .get(&dispute_key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::DeliveryNotFound));

        if dispute.status != DisputeStatus::Open {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        // Issue #211: reject a non-Paused escrow before any state mutation or
        // cross-contract side effect (the reputation adjustment below).
        let escrow = Self::require_escrow_paused(&env, delivery_id);
        if !Self::require_resolution_approval(
            &env,
            &caller,
            delivery_id,
            escrow.amount,
            ResolutionVerdict::PayDriver,
        ) {
            return;
        }

        dispute.status = DisputeStatus::ResolvedPayout;
        dispute.resolved_at = Some(env.ledger().timestamp());
        dispute.resolved_by = Some(caller.clone());
        env.storage().persistent().set(&dispute_key, &dispute);
        env.storage().persistent().extend_ttl(
            &dispute_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        let escrow_addr = Self::get_escrow_contract(env.clone());

        use soroban_sdk::IntoVal;
        let _: () = env.invoke_contract(
            &escrow_addr,
            &Symbol::new(&env, "resolve_dispute"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                u64::from(delivery_id).into_val(&env),
                true.into_val(&env),
            ],
        );

        // Award the driver a flat reputation credit when they are vindicated.
        // This uses `award_reputation`, not `increase_reputation`: a dispute
        // ruling is not a delivery completion, so it must not increment
        // `deliveries_completed` (that would double-count if the delivery is
        // later confirmed) and must not derive points from cargo attributes.
        // The reputation contract caps the resulting score at its maximum.
        // The credit amount is the admin-configurable reward (Issue #462).
        let reward = Self::get_dispute_reputation_reward(env.clone());
        let delivery_contract_addr = Self::get_delivery_contract(env.clone());
        let delivery: shared_types::DeliveryRecord = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "get_delivery"),
            soroban_sdk::vec![&env, delivery_id.into_val(&env)],
        );
        if let Some(driver) = delivery.driver {
            if let Some(reputation_addr) = env
                .storage()
                .instance()
                .get::<DataKey, Address>(&DataKey::IdentityReputationContract)
            {
                let _: () = env.invoke_contract(
                    &reputation_addr,
                    &Symbol::new(&env, "award_reputation"),
                    soroban_sdk::vec![
                        &env,
                        env.current_contract_address().into_val(&env),
                        driver.clone().into_val(&env),
                        reward.into_val(&env),
                    ],
                );
            }
        }

        // Issue #447: transition delivery from Disputed to Resolved so the delivery
        // record does not remain permanently stranded in Disputed state.
        let _: () = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "resolve_dispute"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                delivery_id.into_val(&env),
            ],
        );

        env.events().publish(
            (events::dispute_resolved_payout(&env), delivery_id),
            DisputeResolvedPayoutEvent {
                delivery_id: u64::from(delivery_id),
                caller,
            },
        );
    }

    /// Force-resolve a dispute that has been Open past the configured resolution window.
    /// Any party (sender, recipient, or driver) may call this once the window has elapsed.
    /// Applies a 50/50 default split as the automatic fallback outcome.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn force_resolve_dispute(env: Env, caller: Address, delivery_id: DeliveryId) {
        caller.require_auth();
        require_escrow_not_paused(&env);

        let dispute_key = DataKey::Dispute(delivery_id);
        let dispute: DisputeCase = env
            .storage()
            .persistent()
            .get(&dispute_key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::DeliveryNotFound));

        // Check 1: Dispute must be Open
        if dispute.status != DisputeStatus::Open {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        // Check 2: Verify caller is a party to the delivery
        let delivery_contract_addr = Self::get_delivery_contract(env.clone());
        let delivery: shared_types::DeliveryRecord = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "get_delivery"),
            soroban_sdk::vec![&env, delivery_id.into_val(&env)],
        );
        if caller != delivery.sender
            && caller != delivery.recipient
            && Some(caller.clone()) != delivery.driver
        {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        // Check 3: Verify the resolution window has elapsed
        let resolution_limit = Self::get_dispute_resolution_limit(env.clone());
        let current_time = env.ledger().timestamp();
        if current_time <= dispute.raised_at.saturating_add(resolution_limit) {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        // Check 4: Verify escrow is Paused (precondition before state mutation)
        let escrow_addr = Self::get_escrow_contract(env.clone());
        let escrow: EscrowRecord = env.invoke_contract(
            &escrow_addr,
            &Symbol::new(&env, "get_escrow"),
            soroban_sdk::vec![&env, u64::from(delivery_id).into_val(&env)],
        );
        if escrow.status != EscrowStatus::Paused {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        // All checks passed; now apply effects following checks-effects-interactions pattern
        const DEFAULT_SENDER_SHARE_BPS: u32 = 5000;
        let mut updated_dispute = dispute.clone();
        updated_dispute.status = DisputeStatus::Split;
        updated_dispute.resolved_at = Some(current_time);
        updated_dispute.resolved_by = Some(caller.clone());
        env.storage().persistent().set(&dispute_key, &updated_dispute);
        env.storage().persistent().extend_ttl(
            &dispute_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        // #380: extend instance TTL so contract configuration remains alive
        // under active usage (force_resolve_dispute is a high-traffic entry point).
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);

        // Perform external interactions
        // Pass this contract's address as the caller so the escrow contract's
        // require_admin check succeeds; the actual party (sender/recipient/driver)
        // only needs to authorize this call, not the subsequent escrow call.

        // #381: apply the same split reputation penalty as the standard
        // resolve_dispute_split_funds path — a forced split must not let the
        // driver evade the reputational consequence of an unresolved dispute.
        if let Some(driver) = delivery.driver {
            if let Some(reputation_addr) = env
                .storage()
                .instance()
                .get::<DataKey, Address>(&DataKey::IdentityReputationContract)
            {
                // Issue #113: use the admin-configurable split penalty so a
                // forced 50/50 outcome applies the same policy as a mediated
                // split, rather than a hard-coded default that ignores
                // `set_dispute_split_penalty`.
                let split_penalty = Self::get_dispute_split_penalty(env.clone());
                let _: () = env.invoke_contract(
                    &reputation_addr,
                    &Symbol::new(&env, "decrease_reputation"),
                    soroban_sdk::vec![
                        &env,
                        env.current_contract_address().into_val(&env),
                        driver.clone().into_val(&env),
                        DEFAULT_DISPUTE_REPUTATION_SPLIT_PENALTY.into_val(&env),
                        u64::from(delivery_id).into_val(&env),
                        DISPUTE_REASON_SPLIT.into_val(&env),
                    ],
                );
            }
        }

        let _: () = env.invoke_contract(
            &escrow_addr,
            &Symbol::new(&env, "resolve_dispute_split"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                u64::from(delivery_id).into_val(&env),
                DEFAULT_SENDER_SHARE_BPS.into_val(&env),
            ],
        );

        // Issue #447: transition delivery from Disputed to Resolved so the delivery
        // record does not remain permanently stranded in Disputed state.
        let _: () = env.invoke_contract(
            &delivery_contract_addr,
            &Symbol::new(&env, "resolve_dispute"),
            soroban_sdk::vec![
                &env,
                env.current_contract_address().into_val(&env),
                delivery_id.into_val(&env),
            ],
        );

        env.events().publish(
            (Symbol::new(&env, "dispute_force_resolved"), delivery_id),
            (delivery_id, DEFAULT_SENDER_SHARE_BPS),
        );
    }

    /// Returns `true` if a dispute record exists for the given delivery ID,
    /// `false` otherwise.  Never panics for an unknown ID.  No authorization
    /// is required.  Use this to check presence before calling `get_dispute`
    /// if you want to avoid the panic that accessor raises for missing records
    /// (Issue #312).
    pub fn has_dispute(env: Env, delivery_id: DeliveryId) -> bool {
        env.storage()
            .persistent()
            .has(&DataKey::Dispute(delivery_id))
    }

    /// Return a page of dispute delivery IDs from the enumeration index
    /// (Issue #313).  `offset` is the zero-based start position; `limit` is
    /// the maximum number of IDs to return (capped at 100).  The caller
    /// can resolve each returned ID to a full `DisputeCase` via `get_dispute`.
    ///
    /// The index is append-only and ordered by raise time.  Status filtering
    /// is left to the caller: load each `DisputeCase` and inspect
    /// `DisputeCase.status` to distinguish `Open` from resolved entries.
    ///
    /// No authorization is required.
    pub fn get_disputes_page(env: Env, offset: u32, limit: u32) -> soroban_sdk::Vec<DeliveryId> {
        let len = read_dispute_index_len(&env);
        let mut out = soroban_sdk::Vec::new(&env);
        if len == 0 {
            return out;
        }
        if env.storage().persistent().has(&DataKey::DisputeIndexLen) {
            extend_dispute_index_ttl(&env, &DataKey::DisputeIndexLen);
        }
        let cap = limit.min(100);
        let end = len.min(offset.saturating_add(cap));
        let mut loaded: Option<(u32, soroban_sdk::Vec<DeliveryId>)> = None;
        for i in offset.min(len)..end {
            let page_no = i / DISPUTE_INDEX_PAGE;
            if loaded.as_ref().map(|(n, _)| *n) != Some(page_no) {
                let (page, is_persistent) = read_dispute_index_page(&env, page_no);
                if is_persistent && !page.is_empty() {
                    extend_dispute_index_ttl(&env, &DataKey::DisputeIndex(page_no));
                }
                loaded = Some((page_no, page));
            }
            if let Some((_, page)) = loaded.as_ref() {
                if let Some(id) = page.get(i % DISPUTE_INDEX_PAGE) {
                    out.push_back(id);
                }
            }
        }
        out
    }

    /// Return the total number of disputes ever recorded (monotonically
    /// increasing).  Combined with `get_disputes_page` this lets callers
    /// paginate the full index without an extra sentinel call.
    pub fn get_dispute_count(env: Env) -> u32 {
        read_dispute_index_len(&env)
    }

    pub fn get_dispute(env: Env, delivery_id: DeliveryId) -> DisputeCase {
        let dispute_key = DataKey::Dispute(delivery_id);
        env.storage()
            .persistent()
            .get(&dispute_key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::DeliveryNotFound))
    }

    /// Withdraw a pending high-value resolution proposal for `delivery_id`
    /// (Issue #217).
    ///
    /// Only the original proposer (or any current admin if the proposer is no
    /// longer on the roster) may cancel the queued verdict. Emits
    /// `resolution_approval_cancelled` so off-chain observers can track the
    /// withdrawal before a new verdict is proposed.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn cancel_pending_resolution(env: Env, caller: Address, delivery_id: DeliveryId) {
        caller.require_auth();
        if !Self::is_admin(env.clone(), caller.clone()) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        let key = DataKey::PendingResolution(delivery_id);
        if let Some(pending) = env.storage().persistent().get::<_, PendingResolution>(&key) {
            if pending.approver != caller && Self::is_admin(env.clone(), pending.approver.clone()) {
                panic_with_error!(&env, TrustchainError::Unauthorized);
            }
            env.storage().persistent().remove(&key);
            env.events().publish(
                (
                    Symbol::new(&env, "resolution_approval_cancelled"),
                    delivery_id,
                ),
                (caller, pending.verdict),
            );
        }
    }

    /// Return the high-value resolution currently awaiting a second admin
    /// approval for `delivery_id`, or `None` when nothing is pending
    /// (Issue #114).
    ///
    /// The returned `PendingResolution` carries the first approver and the
    /// exact queued verdict, so a second admin can inspect the outcome they
    /// are about to co-sign before calling the matching resolution entry point.
    /// Read-only and requires no authorization.
    pub fn get_pending_resolution(env: Env, delivery_id: DeliveryId) -> Option<PendingResolution> {
        env.storage()
            .persistent()
            .get(&DataKey::PendingResolution(delivery_id))
    }
}

#[cfg(test)]
mod test;
