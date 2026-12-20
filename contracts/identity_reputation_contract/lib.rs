#![no_std]

use shared_types::{
    events, is_admin, ttl, DriverProfile, DriverRegisteredEvent, DriverReinstatedEvent,
    DriverStatus, DriverSuspendedEvent, TrustchainError, KycStatusUpdatedEvent,
    PendingPeerContractChange, ReputationAwardedEvent, ReputationDecreasedEvent,
    ReputationIncreasedEvent, StorageKey, UserProfile, UserRegisteredEvent,
};
use soroban_sdk::{contract, contractimpl, contracttype, panic_with_error, Address, Env};

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ReputationConfig {
    pub base_points: u32,
    pub heavy_cargo_points: u32,
    pub fragile_points: u32,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    UserProfile(Address),
    DriverProfile(Address),
    AuthorizedContract(Address),
    /// Pending timelocked allowlist grant queued by `set_authorized_contract`
    /// for the given address. Becomes effective after `confirm_authorized_contract`.
    PendingAuthorizedGrant(Address),
    DeliveryContract,
    PendingDeliveryContract,
    DisputeContract,
    PendingDisputeContract,
    EscrowContract,
    PendingEscrowContract,
    ReputationConfig,
    /// Marks a `(driver, delivery_id)` pair as already credited so a delivery
    /// can only ever award reputation once (Issue #118).
    CreditedDelivery(Address, u64),
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum DriverTier {
    Bronze,
    Silver,
    Gold,
}

const MAX_REPUTATION: u32 = 100;
#[rustfmt::skip]
fn reputation_up(score: u32, points: u32) -> u32 { score.saturating_add(points).min(MAX_REPUTATION) }
#[rustfmt::skip]
fn reputation_down(score: u32, points: u32) -> u32 { score.saturating_sub(points) }
const GOLD_TIER_THRESHOLD: u32 = 75;
// Enterprise eligibility is intentionally tied to reaching the Gold tier.
const ENTERPRISE_THRESHOLD: u32 = GOLD_TIER_THRESHOLD;
// Lower bound of the Silver tier: a driver scoring at or above this value (but
// below GOLD_TIER_THRESHOLD) is Silver; below it they are Bronze.
const SILVER_TIER_THRESHOLD: u32 = 50;
// A newly registered driver intentionally starts at the bottom of the Silver
// tier. Deriving the starting score from SILVER_TIER_THRESHOLD makes that policy
// explicit and keeps the two values coupled: the tier boundary and the starting
// score can only ever move together, so neither can silently reclassify every
// new driver relative to the other.
const INITIAL_REPUTATION_SCORE: u32 = SILVER_TIER_THRESHOLD;
const HEAVY_CARGO_GRAMS: u32 = 5000;
const DEFAULT_BASE_POINTS: u32 = 5;
const DEFAULT_HEAVY_CARGO_POINTS: u32 = 3;
const DEFAULT_FRAGILE_POINTS: u32 = 2;

fn require_escrow_not_paused(env: &Env) {
    let escrow_contract: Address = if let Some(escrow) = env
        .storage()
        .instance()
        .get::<_, Address>(&DataKey::EscrowContract)
    {
        escrow
    } else {
        let delivery_contract: Address = env
            .storage()
            .instance()
            .get(&DataKey::DeliveryContract)
            .unwrap_or_else(|| panic_with_error!(env, TrustchainError::NotInitialized));
        env.invoke_contract(
            &delivery_contract,
            &soroban_sdk::Symbol::new(env, "get_escrow_contract"),
            soroban_sdk::vec![env],
        )
    };

    let paused: bool = env.invoke_contract(
        &escrow_contract,
        &soroban_sdk::Symbol::new(env, "is_paused"),
        soroban_sdk::vec![env],
    );
    if paused {
        panic_with_error!(env, TrustchainError::ProtocolPaused);
    }
}

/// Extend the TTL of a peer contract's `AuthorizedContract` grant and of the
/// instance (which holds the delivery/dispute peer addresses).
fn renew_authorized_contract(env: &Env, contract_addr: &Address) {
    env.storage().persistent().extend_ttl(
        &DataKey::AuthorizedContract(contract_addr.clone()),
        ttl::LEDGER_TTL_THRESHOLD,
        ttl::LEDGER_TTL_EXTEND_TO,
    );
    env.storage()
        .instance()
        .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
}

/// Require that `caller` holds an `AuthorizedContract` grant, and renew the
/// grant while it is being used.
///
/// Grants are persistent entries with their own TTL. Previously they were
/// only extended when `set_authorized_contract` wrote them, so a delivery or
/// dispute peer that kept calling the reputation entry points every day could
/// still have its grant archived once that one-off extension ran out, after
/// which it would lose permission until an admin re-granted it. Renewing on
/// every authorized use ties the grant's lifetime to the peer's activity; a
/// grant that is genuinely unused still ages out normally. Unauthorized
/// callers fail before any write, and the `is_authorized_contract` query
/// remains read-only (Issue #392).
fn require_authorized_contract(env: &Env, caller: &Address) {
    if !IdentityReputationContract::is_authorized_contract(env.clone(), caller.clone()) {
        panic_with_error!(env, TrustchainError::Unauthorized);
    }
    renew_authorized_contract(env, caller);
}

/// A suspended driver's profile is frozen for audit purposes: the reputation
/// minting entry points (`increase_reputation`, `award_reputation`) must
/// reject updates while `DriverStatus::Suspended` is set.  Penalties
/// (`decrease_reputation`) deliberately do **not** use this gate — disciplinary
/// action, e.g. a dispute ruling against the driver, must still land while the
/// driver is suspended, otherwise suspension would shield wrongdoers from
/// punishment.
fn require_driver_not_suspended(env: &Env, profile: &DriverProfile) {
    if profile.status == DriverStatus::Suspended {
        panic_with_error!(env, TrustchainError::InvalidState);
    }
}

/// Atomically move reputation-writer authorization from `old_peer` to
/// `new_peer`.
///
/// Peer rotation must keep the active peer address and the reputation
/// allowlist in sync (Issue #117): the retired peer loses its
/// `AuthorizedContract` flag in the same call that grants it to the
/// replacement, so there is never a window where both (or neither) are
/// authorized. Revocation of the replaced peer therefore takes effect
/// immediately at confirmation time.
fn rotate_authorized_peer(env: &Env, old_peer: &Address, new_peer: &Address) {
    if old_peer == new_peer {
        // No-op rotation: keep the existing grant untouched.
        return;
    }
    env.storage()
        .persistent()
        .remove(&DataKey::AuthorizedContract(old_peer.clone()));
    let key = DataKey::AuthorizedContract(new_peer.clone());
    env.storage().persistent().set(&key, &true);
    env.storage().persistent().extend_ttl(
        &key,
        ttl::LEDGER_TTL_THRESHOLD,
        ttl::LEDGER_TTL_EXTEND_TO,
    );
}

#[contract]
pub struct IdentityReputationContract;

#[contractimpl]
impl IdentityReputationContract {
    pub fn init(env: Env, admin: Address, delivery_contract: Address, dispute_contract: Address) {
        if env.storage().instance().has(&StorageKey::Admin) {
            panic_with_error!(&env, TrustchainError::AlreadyInitialized);
        }
        admin.require_auth();
        // Issue #94: admin, delivery_contract and dispute_contract must all
        // be distinct, non-self addresses before any is persisted.
        shared_types::validate_init_addresses(&env, &[&admin, &delivery_contract, &dispute_contract]);
        env.storage().instance().set(&StorageKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::DeliveryContract, &delivery_contract);
        env.storage()
            .instance()
            .set(&DataKey::DisputeContract, &dispute_contract);

        // Register the initial two authorized contracts through the allowlist so
        // they can be revoked or rotated later without a contract migration.
        // Grants are renewed on every authorized use afterwards.
        for contract_addr in [delivery_contract, dispute_contract] {
            env.storage()
                .persistent()
                .set(&DataKey::AuthorizedContract(contract_addr.clone()), &true);
            renew_authorized_contract(&env, &contract_addr);
        }
    }

    pub fn get_admin(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&StorageKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NotInitialized))
    }

    /// Grant or revoke a contract's ability to adjust driver reputation.
    ///
    /// **Revocation** (`authorized: false`) takes effect immediately so a
    /// compromised or retired peer can be cut off without delay.
    ///
    /// **Grants** (`authorized: true`) are timelocked: calling this queues a
    /// `PendingAuthorizedGrant` that becomes effective only after
    /// `PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS` and a separate
    /// `confirm_authorized_contract` call.  This prevents a compromised
    /// admin key from silently whitelisting a malicious contract in a single
    /// transaction (Issue #278).
    ///
    /// Publishes `authorized_contract_updated` so allowlist changes are
    /// visible to indexers and monitoring (Issue #465).
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_authorized_contract(
        env: Env,
        admin: Address,
        contract_addr: Address,
        authorized: bool,
    ) {
        admin.require_auth();
        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        if authorized {
            // Queue a timelocked grant — the new address cannot call
            // reputation entry points until `confirm_authorized_contract`
            // confirms it after the review window.
            let activates_at = env
                .ledger()
                .timestamp()
                .saturating_add(shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS);
            env.storage().persistent().set(
                &DataKey::PendingAuthorizedGrant(contract_addr.clone()),
                &activates_at,
            );
            env.storage().persistent().extend_ttl(
                &DataKey::PendingAuthorizedGrant(contract_addr.clone()),
                ttl::LEDGER_TTL_THRESHOLD,
                ttl::LEDGER_TTL_EXTEND_TO,
            );
        } else {
            // Revocation is immediate — no timelock needed.
            let key = DataKey::AuthorizedContract(contract_addr.clone());
            env.storage().persistent().remove(&key);
        }
        env.events().publish(
            (events::authorized_contract_updated(&env),),
            (admin, contract_addr, authorized),
        );
    }

    /// Confirm a pending allowlist grant queued by `set_authorized_contract`.
    ///
    /// Any caller may submit the confirmation once the timelock has elapsed;
    /// the submitter pays the transaction fee but cannot influence the outcome
    /// (the grant address was fixed at proposal time).
    #[allow(deprecated)]
    pub fn confirm_authorized_contract(env: Env, contract_addr: Address) {
        let pending_key = DataKey::PendingAuthorizedGrant(contract_addr.clone());
        let activates_at: u64 = env
            .storage()
            .persistent()
            .get(&pending_key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NoPendingContractChange));
        if env.ledger().timestamp() < activates_at {
            panic_with_error!(&env, TrustchainError::ContractChangeTimelockNotElapsed);
        }
        let key = DataKey::AuthorizedContract(contract_addr.clone());
        env.storage().persistent().set(&key, &true);
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.storage().persistent().remove(&pending_key);
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_reputation_config(env: Env, admin: Address, config: ReputationConfig) {
        admin.require_auth();
        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        // Upper-bound validation: each point field must not exceed MAX_REPUTATION.
        // A single-delivery point award above MAX_REPUTATION is nonsensical — it
        // would allow one delivery to pin any driver at the tier ceiling,
        // destroying reputation scaling economics (Issue #391).
        if config.base_points > MAX_REPUTATION
            || config.heavy_cargo_points > MAX_REPUTATION
            || config.fragile_points > MAX_REPUTATION
        {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        // Lower-bound validation: zero-point awards are no-ops and indicate a
        // misconfigured transaction rather than intentional policy.
        if config.base_points == 0 {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        env.storage()
            .instance()
            .set(&DataKey::ReputationConfig, &config);
        env.events()
            .publish((events::reputation_config_updated(&env),), (admin, config));
    }

    pub fn get_reputation_config(env: Env) -> ReputationConfig {
        env.storage()
            .instance()
            .get(&DataKey::ReputationConfig)
            .unwrap_or(ReputationConfig {
                base_points: DEFAULT_BASE_POINTS,
                heavy_cargo_points: DEFAULT_HEAVY_CARGO_POINTS,
                fragile_points: DEFAULT_FRAGILE_POINTS,
            })
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_delivery_contract(env: Env, admin: Address, delivery_contract: Address) {
        admin.require_auth();
        if !is_admin(&env, &admin) {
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
                proposed_by: admin.clone(),
                activates_at,
            },
        );
        env.storage().instance().extend_ttl(
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.events().publish(
            (soroban_sdk::Symbol::new(&env, "delivery_contract_proposed"),),
            (admin, delivery_contract, activates_at),
        );
    }

    #[allow(deprecated)]
    pub fn confirm_delivery_contract(env: Env) {
        let pending: PendingPeerContractChange = env
            .storage()
            .instance()
            .get(&DataKey::PendingDeliveryContract)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NoPendingContractChange));
        if env.ledger().timestamp() < pending.activates_at {
            panic_with_error!(&env, TrustchainError::ContractChangeTimelockNotElapsed);
        }
        let old_delivery_contract: Option<Address> =
            env.storage().instance().get(&DataKey::DeliveryContract);
        if let Some(old_peer) = old_delivery_contract {
            rotate_authorized_peer(&env, &old_peer, &pending.address);
        } else {
            // No previous peer recorded: grant the new peer directly.
            let key = DataKey::AuthorizedContract(pending.address.clone());
            env.storage().persistent().set(&key, &true);
            env.storage().persistent().extend_ttl(
                &key,
                ttl::LEDGER_TTL_THRESHOLD,
                ttl::LEDGER_TTL_EXTEND_TO,
            );
        }
        env.storage()
            .instance()
            .set(&DataKey::DeliveryContract, &pending.address);
        env.storage()
            .instance()
            .remove(&DataKey::PendingDeliveryContract);
        env.storage().instance().extend_ttl(
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.events().publish(
            (events::delivery_contract_updated(&env),),
            (pending.proposed_by, pending.address),
        );
    }

    pub fn get_pending_delivery_contract(env: Env) -> Option<PendingPeerContractChange> {
        env.storage()
            .instance()
            .get(&DataKey::PendingDeliveryContract)
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_dispute_contract(env: Env, admin: Address, dispute_contract: Address) {
        admin.require_auth();
        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        let activates_at = env
            .ledger()
            .timestamp()
            .saturating_add(shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS);
        env.storage().instance().set(
            &DataKey::PendingDisputeContract,
            &PendingPeerContractChange {
                address: dispute_contract.clone(),
                proposed_by: admin.clone(),
                activates_at,
            },
        );
        env.storage().instance().extend_ttl(
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.events().publish(
            (soroban_sdk::Symbol::new(&env, "dispute_contract_proposed"),),
            (admin, dispute_contract, activates_at),
        );
    }

    #[allow(deprecated)]
    pub fn confirm_dispute_contract(env: Env) {
        let pending: PendingPeerContractChange = env
            .storage()
            .instance()
            .get(&DataKey::PendingDisputeContract)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NoPendingContractChange));
        if env.ledger().timestamp() < pending.activates_at {
            panic_with_error!(&env, TrustchainError::ContractChangeTimelockNotElapsed);
        }
        let old_dispute_contract: Option<Address> =
            env.storage().instance().get(&DataKey::DisputeContract);
        if let Some(old_peer) = old_dispute_contract {
            rotate_authorized_peer(&env, &old_peer, &pending.address);
        } else {
            let key = DataKey::AuthorizedContract(pending.address.clone());
            env.storage().persistent().set(&key, &true);
            env.storage().persistent().extend_ttl(
                &key,
                ttl::LEDGER_TTL_THRESHOLD,
                ttl::LEDGER_TTL_EXTEND_TO,
            );
        }
        env.storage()
            .instance()
            .set(&DataKey::DisputeContract, &pending.address);
        env.storage()
            .instance()
            .remove(&DataKey::PendingDisputeContract);
        env.storage().instance().extend_ttl(
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.events().publish(
            (events::dispute_contract_updated(&env),),
            (pending.proposed_by, pending.address),
        );
    }

    pub fn get_pending_dispute_contract(env: Env) -> Option<PendingPeerContractChange> {
        env.storage()
            .instance()
            .get(&DataKey::PendingDisputeContract)
    }

    pub fn get_delivery_contract(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::DeliveryContract)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NotInitialized))
    }

    pub fn get_dispute_contract(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::DisputeContract)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NotInitialized))
    }

    /// Propose an escrow contract address. The address takes effect only
    /// after the three-day review period and a separate confirmation.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_escrow_contract(env: Env, admin: Address, escrow_contract: Address) {
        admin.require_auth();
        if !is_admin(&env, &admin) {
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
                proposed_by: admin.clone(),
                activates_at,
            },
        );
        env.storage().instance().extend_ttl(
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.events().publish(
            (soroban_sdk::Symbol::new(&env, "escrow_contract_proposed"),),
            (admin, escrow_contract, activates_at),
        );
    }

    /// Activate the pending escrow contract once its timelock has elapsed.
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
        env.storage().instance().extend_ttl(
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.events().publish(
            (soroban_sdk::Symbol::new(&env, "escrow_contract_updated"),),
            (pending.proposed_by, pending.address),
        );
    }

    pub fn get_pending_escrow_contract(env: Env) -> Option<PendingPeerContractChange> {
        env.storage().instance().get(&DataKey::PendingEscrowContract)
    }

    pub fn get_escrow_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::EscrowContract)
    }

    pub fn is_authorized_contract(env: Env, contract_addr: Address) -> bool {
        let key = DataKey::AuthorizedContract(contract_addr);
        // Read-only check: TTL extension is intentionally omitted here.
        // Extending TTL inside a query function incurs unexpected write fees
        // and violates read-only semantics (Issue #392). Grants are renewed
        // by set_authorized_contract and by every authorized use of a
        // reputation entry point (see `require_authorized_contract`).
        env.storage().persistent().get(&key).unwrap_or(false)
    }

    /// Read-only existence check for a driver profile.
    ///
    /// Like `get_driver_profile`, this deliberately does **not** extend the
    /// profile's TTL (Issue #392). An *archived* profile is not a missing
    /// one: Soroban keeps archived persistent entries and restores them when
    /// a transaction's footprint includes them, so a simulated call reports
    /// that a restore is required rather than returning `false`. See
    /// `extend_driver_profile_ttl` for the recovery path.
    pub fn has_driver_profile(env: Env, driver: Address) -> bool {
        let key = DataKey::DriverProfile(driver);
        env.storage()
            .persistent()
            .get::<_, DriverProfile>(&key)
            .is_some()
    }

    /// Register a new driver profile, or return the existing one.
    ///
    /// Idempotent by design, mirroring `register_user`: when a profile already
    /// exists for `driver` it is returned unchanged (no event, no state
    /// mutation). This preserves the suspension invariant — a suspended driver
    /// cannot reset their score by re-registering, because re-registration is a
    /// no-op — while removing the `AlreadyInitialized` panic that forced
    /// cross-contract callers (e.g. `fleet_management_contract::register_fleet`)
    /// to defend with their own `has_driver_profile` pre-checks.
    ///
    /// Archival recovery: when a returning driver calls this after a long
    /// absence, their (restored) profile is returned with its history intact
    /// and its TTL is extended, so the profile cannot silently lapse into
    /// archival again right after the driver comes back.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn register_driver(env: Env, driver: Address) -> DriverProfile {
        driver.require_auth();
        let key = DataKey::DriverProfile(driver.clone());
        if let Some(existing) = env.storage().persistent().get::<_, DriverProfile>(&key) {
            env.storage().persistent().extend_ttl(
                &key,
                ttl::LEDGER_TTL_THRESHOLD,
                ttl::LEDGER_TTL_EXTEND_TO,
            );
            return existing;
        }

        let profile = DriverProfile {
            address: driver.clone(),
            deliveries_completed: 0,
            reputation_score: INITIAL_REPUTATION_SCORE,
            registered_at: env.ledger().timestamp(),
            kyc_verified: false,
            status: DriverStatus::Active,
        };

        env.storage().persistent().set(&key, &profile);
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::driver_registered(&env),),
            DriverRegisteredEvent {
                driver,
                kyc_verified: profile.kyc_verified,
                starting_score: profile.reputation_score,
            },
        );

        profile
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn register_user(env: Env, user: Address) -> UserProfile {
        user.require_auth();
        let registered_at = env.ledger().timestamp();

        let profile = UserProfile {
            address: user.clone(),
            registered_at,
        };

        let key = DataKey::UserProfile(user.clone());
        if env.storage().persistent().has(&key) {
            return env.storage().persistent().get(&key).unwrap();
        }

        env.storage().persistent().set(&key, &profile);
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::user_registered(&env),),
            UserRegisteredEvent { user },
        );

        profile
    }

    pub fn get_user_profile(env: Env, user: Address) -> UserProfile {
        let key = DataKey::UserProfile(user);
        let profile: UserProfile = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));
        profile
    }

    pub fn has_user_profile(env: Env, user: Address) -> bool {
        let key = DataKey::UserProfile(user);
        env.storage().persistent().has(&key)
    }

    /// Extend the TTL of an existing driver profile so it is not archived.
    ///
    /// Read paths (`get_driver_profile`, `has_driver_profile`,
    /// `is_driver_suspended`) never extend TTL (Issue #392), so a driver who
    /// is registered but inactive for longer than `LEDGER_TTL_EXTEND_TO`
    /// ledgers would otherwise have their profile archived. This entry point
    /// is permissionless — anyone may pay to keep a profile live (a keeper,
    /// a fleet operator, or the driver) — and it never changes the profile's
    /// contents, so it grants no capability beyond paying rent.
    ///
    /// If the profile is already archived, the submitting transaction must
    /// include it in its footprint, which restores it (simulation adds the
    /// restore automatically on protocol 23+). Returns the profile.
    ///
    /// Panics with `ProviderNotFound` when no profile was ever registered.
    pub fn extend_driver_profile_ttl(env: Env, driver: Address) -> DriverProfile {
        let key = DataKey::DriverProfile(driver);
        let profile: DriverProfile = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        profile
    }

    pub fn get_driver_profile(env: Env, driver: Address) -> DriverProfile {
        let key = DataKey::DriverProfile(driver);
        let profile: DriverProfile = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));
        profile
    }

    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn update_driver_kyc_status(env: Env, admin: Address, driver: Address, kyc_verified: bool) {
        admin.require_auth();
        // Issue #458: deliberately NOT gated on require_escrow_not_paused.
        // KYC moderation is global identity data, independent of the escrow
        // lifecycle, so it must stay administrable during an escrow pause.

        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let key = DataKey::DriverProfile(driver.clone());
        let mut profile: DriverProfile = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));

        profile.kyc_verified = kyc_verified;

        env.storage().persistent().set(&key, &profile);
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::kyc_status_updated(&env),),
            KycStatusUpdatedEvent {
                driver,
                kyc_verified,
            },
        );
    }

    /// Credit a driver for a completed delivery.
    ///
    /// Rejected with `InvalidState` while the driver is suspended — a frozen
    /// profile must not gain reputation until `reinstate_driver` restores it.
    ///
    /// Each `(driver, delivery_id)` pair is credited at most once: a replayed
    /// delivery ID is rejected with `DuplicateDelivery` before any state is
    /// mutated, so neither the score nor `deliveries_completed` can be inflated
    /// by a buggy or newly allowlisted caller (Issue #118).
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn increase_reputation(
        env: Env,
        caller: Address,
        driver: Address,
        delivery_id: u64,
        weight_grams: u32,
        fragile: bool,
    ) {
        let delivery_contract = Self::get_delivery_contract(env.clone());
        let dispute_contract = Self::get_dispute_contract(env.clone());
        if caller != delivery_contract && caller != dispute_contract {
            require_escrow_not_paused(&env);
        }
        require_authorized_contract(&env, &caller);
        caller.require_auth();

        let key = DataKey::DriverProfile(driver.clone());
        let mut profile: DriverProfile = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));

        require_driver_not_suspended(&env, &profile);

        // Issue #118: reject replays before touching any state. The marker is
        // only written after every validation below has passed, so a failed
        // call never marks a delivery as credited.
        let credited_key = DataKey::CreditedDelivery(driver.clone(), delivery_id);
        if env.storage().persistent().has(&credited_key) {
            panic_with_error!(&env, TrustchainError::DuplicateDelivery);
        }

        let config = Self::get_reputation_config(env.clone());

        // Issue #437: accumulate the per-delivery point total with saturating
        // addition. `points` is derived from admin-configurable
        // `ReputationConfig` fields; a raw `+=` here is an unchecked `u32`
        // addition that can overflow (and panic, since the release profile
        // enables `overflow-checks`) if a large `base_points` /
        // `heavy_cargo_points` / `fragile_points` is ever configured. An
        // overflow here would permanently brick reputation credit for every
        // subsequent delivery. Saturating keeps the total well-defined and
        // leaves the actual score update to `reputation_up`, which is the
        // single place the `MAX_REPUTATION` ceiling is applied.
        let mut points: u32 = config.base_points;
        if weight_grams > HEAVY_CARGO_GRAMS {
            points = points.saturating_add(config.heavy_cargo_points);
        }
        if fragile {
            points = points.saturating_add(config.fragile_points);
        }

        let old_score = profile.reputation_score;
        let new_score = reputation_up(old_score, points);
        let applied_delta = new_score.saturating_sub(old_score);
        profile.reputation_score = new_score;
        if profile.deliveries_completed == u32::MAX {
            env.events().publish(
                (soroban_sdk::Symbol::new(&env, "driver_deliveries_capped"),),
                (driver.clone(), profile.deliveries_completed),
            );
        } else {
            profile.deliveries_completed = profile.deliveries_completed.saturating_add(1);
        }

        env.storage().persistent().set(&key, &profile);
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        // Record the credited delivery so it can never be replayed.
        env.storage().persistent().set(&credited_key, &true);
        env.storage().persistent().extend_ttl(
            &credited_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::reputation_increased(&env),),
            ReputationIncreasedEvent {
                driver,
                delivery_id,
                points,
                applied_delta,
                new_score,
            },
        );
    }

    /// Returns `true` if `delivery_id` has already credited `driver`.
    pub fn is_delivery_credited(env: Env, driver: Address, delivery_id: u64) -> bool {
        let key = DataKey::CreditedDelivery(driver, delivery_id);
        env.storage().persistent().has(&key)
    }

    /// Penalize a driver by `points` (e.g. after an adverse dispute ruling).
    ///
    /// Deliberately **not** gated on driver suspension: penalties must still
    /// land while a driver is suspended, otherwise suspension would shield
    /// wrongdoers from punishment. Only the reputation-minting entry points
    /// (`increase_reputation`, `award_reputation`) freeze on suspension.
    ///
    /// The emitted `ReputationDecreasedEvent` carries the dispute context so
    /// indexers can attribute the penalty to the case that caused it:
    /// `delivery_id` identifies the delivery under dispute, `reason` is a
    /// caller-supplied reason code (e.g. the dispute ruling), `actor` is the
    /// authenticated caller that applied the penalty, and `resulting_score` is
    /// the driver's reputation score after the deduction.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn decrease_reputation(
        env: Env,
        caller: Address,
        driver: Address,
        delivery_id: u64,
        points: u32,
        reason: u32,
    ) {
        let delivery_contract = Self::get_delivery_contract(env.clone());
        let dispute_contract = Self::get_dispute_contract(env.clone());
        if caller != delivery_contract && caller != dispute_contract {
            require_escrow_not_paused(&env);
        }
        require_authorized_contract(&env, &caller);
        caller.require_auth();

        let key = DataKey::DriverProfile(driver.clone());
        let mut profile: DriverProfile = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));

        profile.reputation_score = reputation_down(profile.reputation_score, points);
        let resulting_score = profile.reputation_score;

        env.storage().persistent().set(&key, &profile);
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::reputation_decreased(&env),),
            ReputationDecreasedEvent {
                driver,
                delivery_id,
                points,
                reason,
                actor: caller,
                resulting_score,
            },
        );
    }

    /// Apply a flat reputation award to a driver, mirroring `decrease_reputation`.
    ///
    /// Unlike `increase_reputation`, this does **not** derive points from cargo
    /// weight/fragility and does **not** increment `deliveries_completed` — a
    /// dispute ruling in the driver's favour is not a delivery completion, and
    /// counting it as one would double-count if the delivery is later confirmed.
    /// The resulting score is still capped at `MAX_REPUTATION`.
    ///
    /// Rejected with `InvalidState` while the driver is suspended — a frozen
    /// profile must not gain reputation until `reinstate_driver` restores it.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn award_reputation(env: Env, caller: Address, driver: Address, points: u32) {
        let delivery_contract = Self::get_delivery_contract(env.clone());
        let dispute_contract = Self::get_dispute_contract(env.clone());
        if caller != delivery_contract && caller != dispute_contract {
            require_escrow_not_paused(&env);
        }
        require_authorized_contract(&env, &caller);
        caller.require_auth();

        let key = DataKey::DriverProfile(driver.clone());
        let mut profile: DriverProfile = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));

        require_driver_not_suspended(&env, &profile);

        let old_score = profile.reputation_score;
        let new_score = reputation_up(old_score, points);
        let applied_delta = new_score.saturating_sub(old_score);
        profile.reputation_score = new_score;

        env.storage().persistent().set(&key, &profile);
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::reputation_awarded(&env),),
            ReputationAwardedEvent {
                driver,
                points,
                applied_delta,
                new_score,
            },
        );
    }

    pub fn get_driver_tier(env: Env, driver: Address) -> DriverTier {
        let profile = Self::get_driver_profile(env, driver);
        let score = profile.reputation_score;
        if score >= GOLD_TIER_THRESHOLD {
            DriverTier::Gold
        } else if score >= SILVER_TIER_THRESHOLD {
            DriverTier::Silver
        } else {
            DriverTier::Bronze
        }
    }

    /// Returns `true` when the driver is eligible for enterprise work.
    ///
    /// Eligibility reflects **both** the reputation score threshold
    /// (`ENTERPRISE_THRESHOLD`) and the driver's current operational status:
    /// a driver whose `DriverProfile.status` is `DriverStatus::Suspended` is
    /// ineligible regardless of how high their score is.  Suspension is stored
    /// separately from the score, so checking the score alone would let a
    /// suspended high-score driver appear eligible to integrations relying on
    /// this view.
    pub fn is_eligible_for_enterprise(env: Env, driver: Address) -> bool {
        let profile = Self::get_driver_profile(env, driver);
        profile.status == DriverStatus::Active && profile.reputation_score >= ENTERPRISE_THRESHOLD
    }

    // ── Driver suspension lifecycle ───────────────────────────────────────────

    /// Suspend a registered driver.
    ///
    /// Sets `DriverProfile.status` to `DriverStatus::Suspended`.  The profile
    /// record is preserved — history (reputation, deliveries, KYC) is never
    /// erased.  This prevents a suspended driver from calling `register_driver`
    /// again to reset their score, since that function is idempotent and
    /// returns the existing profile unchanged.
    ///
    /// Reputation minting (`increase_reputation`, `award_reputation`) is
    /// rejected with `InvalidState` while the driver is suspended; penalties
    /// (`decrease_reputation`) still apply.  Gating `assign_driver` on
    /// suspension status lives in `delivery_contract`.
    ///
    /// **Authorization:** Admin or an authorized contract.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional
    pub fn suspend_driver(env: Env, caller: Address, driver: Address) {
        caller.require_auth();
        if !is_admin(&env, &caller) {
            require_authorized_contract(&env, &caller);
        }

        let key = DataKey::DriverProfile(driver.clone());
        let mut profile: DriverProfile = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));

        if profile.status == DriverStatus::Suspended {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        profile.status = DriverStatus::Suspended;
        env.storage().persistent().set(&key, &profile);
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::driver_suspended(&env),),
            DriverSuspendedEvent {
                driver,
                admin: caller,
            },
        );
    }

    /// Reinstate a previously suspended driver.
    ///
    /// Sets `DriverProfile.status` back to `DriverStatus::Active`.  All
    /// accumulated reputation and delivery history is retained.
    ///
    /// **Authorization:** Admin only.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional
    pub fn reinstate_driver(env: Env, admin: Address, driver: Address) {
        admin.require_auth();
        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let key = DataKey::DriverProfile(driver.clone());
        let mut profile: DriverProfile = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::ProviderNotFound));

        if profile.status != DriverStatus::Suspended {
            panic_with_error!(&env, TrustchainError::InvalidState);
        }

        profile.status = DriverStatus::Active;
        env.storage().persistent().set(&key, &profile);
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::driver_reinstated(&env),),
            DriverReinstatedEvent {
                driver,
                admin,
            },
        );
    }

    /// Returns `true` if the driver's profile exists and is currently suspended.
    pub fn is_driver_suspended(env: Env, driver: Address) -> bool {
        let key = DataKey::DriverProfile(driver);
        let profile: Option<DriverProfile> = env.storage().persistent().get(&key);
        matches!(profile.map(|p| p.status), Some(DriverStatus::Suspended))
    }
}

#[cfg(test)]
mod test;
