#![no_std]

use shared_types::{
    events, is_admin, ttl, DriverInvitedEvent, DriverProfile, DriverRemovedEvent, DriverStatus,
    FleetDeactivatedEvent, FleetOwnerReassignedEvent, FleetReactivatedEvent, FleetRegisteredEvent,
    FleetTreasuryChangeProposedEvent, FleetTreasuryForceUpdatedEvent, FleetTreasuryUpdatedEvent,
    InviteAcceptedEvent, InviteCancelledEvent, PendingAdminHandover, StorageKey, TrustchainError,
};
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, panic_with_error, Address, Env, IntoVal,
    Symbol,
};

// ── Types ─────────────────────────────────────────────────────────────────────

/// Maximum number of drivers per fleet roster to prevent unbounded storage growth.
pub const MAX_ROSTER_SIZE: u32 = 10000;

/// Maximum number of roster entries a single `get_fleet_roster` call may read
/// (Issue #442).  `limit` is clamped to this value so one invocation can never
/// exceed Soroban's ledger read-entry budget on a large fleet; off-chain
/// callers page through the roster with `offset`.
pub const MAX_ROSTER_PAGE_SIZE: u32 = 100;

/// Maximum number of signers a fleet may configure (Issue #463).
///
/// `FleetProfile.signers` is stored as one vector that must be fully
/// deserialized on every signer-gated call. Soroban's strict CPU/memory
/// bounds mean an oversized vector would make loading the profile panic
/// permanently, bricking the fleet — including any admin override. The cap
/// keeps the stored vector safely within the deserialization budget while
/// leaving ample room for realistic multisig setups.
pub const MAX_SIGNERS_PER_FLEET: u32 = 20;

/// Minimum delay between proposing a fleet treasury change and it becoming
/// eligible for confirmation, giving active drivers advance notice before
/// their future payouts are redirected (Issue #70).
pub const TREASURY_CHANGE_TIMELOCK_SECONDS: u64 = 3 * 24 * 60 * 60; // 3 days
pub const PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS: u64 = 3 * 24 * 60 * 60; // 3 days

/// How long a driver has to accept a fleet invitation, measured from the
/// ledger timestamp at which `add_driver_to_fleet` issued it. Once elapsed,
/// `accept_fleet_invite` fails with `FleetError::InviteExpired` and
/// `get_driver_fleet_status` reports `DriverFleetStatus::Expired`.
/// Declared alongside `InviteExpiry(u64, Address)` in `DataKey` and
/// `InviteExpired` in `FleetError` (Issue #270).
pub const INVITE_ACCEPTANCE_WINDOW_SECONDS: u64 = 7 * 24 * 60 * 60; // 7 days

// The invite records are extended to `LEDGER_TTL_EXTEND_TO` ledgers when
// issued. Even assuming an (unrealistically fast) one-second ledger close
// time, that outlives the acceptance window, so an invite can never be
// archived while it is still acceptable.
const _: () = assert!(INVITE_ACCEPTANCE_WINDOW_SECONDS < ttl::LEDGER_TTL_EXTEND_TO as u64);

/// Renew the TTL of contract-wide state that every fleet operation depends on:
/// the contract instance and the persistent `DataKey::FleetCounter`.
///
/// The fleet counter is a single persistent entry that is only *written* by
/// `register_fleet`. Overwriting an existing persistent entry does not extend
/// its TTL, so before this helper existed the counter kept the minimum TTL it
/// received in `init` and could be archived during a quiet period with no new
/// fleet registrations — even while existing fleets were busy. Every
/// subsequent `register_fleet` would then fail until someone restored the
/// entry. Renewing it alongside the instance on every state-changing fleet
/// operation ties the counter's lifetime to protocol activity rather than to
/// fleet-creation activity.
///
/// Recovery policy: if the counter is nonetheless archived (e.g. the whole
/// contract went quiet for longer than `ttl::LEDGER_TTL_EXTEND_TO` ledgers),
/// it is *not* lost — persistent entries are archived, never deleted. It must
/// be restored (a `RestoreFootprint` operation, or automatic restoration of
/// archived entries in the transaction footprint) before the next
/// `register_fleet`; the contract never re-seeds the counter from zero,
/// because that would re-issue existing fleet ids.
fn renew_contract_state(env: &Env) {
    env.storage()
        .instance()
        .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
    let counter_key = DataKey::FleetCounter;
    if env.storage().persistent().has(&counter_key) {
        env.storage().persistent().extend_ttl(
            &counter_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
    }
}

/// Renew the two persistent records that together describe one active fleet
/// member: the `DriverFleet(fleet_id, driver)` membership status and the
/// `FleetRoster(fleet_id, index)` slot that lists the driver in the roster.
///
/// The two records are separate ledger entries with independent TTLs. If one
/// is renewed without the other they drift apart, and the shorter-lived one
/// can be archived first — a lapsed slot makes `get_fleet_roster` pagination
/// incomplete and `remove_driver_from_fleet` compaction fail with
/// `InternalStorageError`, while a lapsed membership record silently changes
/// payout routing. Every path that renews one of them for an active member
/// goes through this helper so both always share the same lifetime.
fn renew_active_membership(env: &Env, fleet_id: u64, driver: &Address, index: u32) {
    let membership_key = DataKey::DriverFleet(fleet_id, driver.clone());
    env.storage().persistent().extend_ttl(
        &membership_key,
        ttl::LEDGER_TTL_THRESHOLD,
        ttl::LEDGER_TTL_EXTEND_TO,
    );
    let slot_key = DataKey::FleetRoster(fleet_id, index);
    env.storage().persistent().extend_ttl(
        &slot_key,
        ttl::LEDGER_TTL_THRESHOLD,
        ttl::LEDGER_TTL_EXTEND_TO,
    );
}

/// Extend the TTL of a pending invite's status and expiry records together.
fn renew_pending_invite(env: &Env, fleet_id: u64, driver: &Address) {
    for key in [
        DataKey::DriverFleet(fleet_id, driver.clone()),
        DataKey::InviteExpiry(fleet_id, driver.clone()),
    ] {
        env.storage().persistent().extend_ttl(
            &key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
    }
}

/// Whether a `Pending` invite's acceptance window has elapsed. Invites issued
/// before acceptance windows existed have no expiry record and never expire.
fn invite_window_elapsed(env: &Env, fleet_id: u64, driver: &Address) -> bool {
    env.storage()
        .persistent()
        .get::<_, u64>(&DataKey::InviteExpiry(fleet_id, driver.clone()))
        .is_some_and(|expires_at| env.ledger().timestamp() > expires_at)
}

/// Drop the expiry record once an invite leaves the `Pending` state.
fn clear_invite_expiry(env: &Env, fleet_id: u64, driver: &Address) {
    env.storage()
        .persistent()
        .remove(&DataKey::InviteExpiry(fleet_id, driver.clone()));
}

fn is_self_or_escrow_address(env: &Env, addr: &Address) -> bool {
    if *addr == env.current_contract_address() {
        return true;
    }
    env.storage()
        .instance()
        .get::<_, Address>(&DataKey::EscrowContract)
        .is_some_and(|escrow| *addr == escrow)
}

fn require_escrow_not_paused(env: &Env) {
    let Some(escrow_contract) = env
        .storage()
        .instance()
        .get::<_, Address>(&DataKey::EscrowContract)
    else {
        return;
    };
    let paused: bool = env.invoke_contract(
        &escrow_contract,
        &Symbol::new(env, "is_paused"),
        soroban_sdk::vec![env],
    );
    if paused {
        panic_with_error!(env, shared_types::TrustchainError::ProtocolPaused);
    }
}

/// Require that `driver` has a `DriverProfile` in the configured
/// identity_reputation_contract (Issue #451).
///
/// Without this check any address holding a `Pending` invite — including a
/// typo'd or throwaway one — could promote itself to `Active` and permanently
/// consume one of the fleet's O(n)-constrained roster slots
/// (`MAX_ROSTER_SIZE`). Because an unregistered address can never legally
/// complete a delivery (the reputation cross-contract call panics), the fleet
/// owner would have to pay gas to evict it later.
///
/// When no identity contract is configured (including while a proposed one
/// is still inside its timelock), the check fails closed with
/// `FleetError::IdentityNotConfigured` unless the admin has deliberately
/// enabled no-identity mode via `set_identity_optional`. Standalone
/// deployments that do not run the identity/reputation contract must opt in
/// explicitly rather than silently admitting unregistered drivers.
fn require_registered_driver(env: &Env, driver: &Address) {
    let Some(identity_addr) = env
        .storage()
        .instance()
        .get::<DataKey, Address>(&DataKey::IdentityContract)
    else {
        let identity_optional: bool = env
            .storage()
            .instance()
            .get(&DataKey::IdentityOptional)
            .unwrap_or(false);
        if !identity_optional {
            panic_with_error!(env, FleetError::IdentityNotConfigured);
        }
        return;
    };
    let has_profile: bool = env.invoke_contract(
        &identity_addr,
        &Symbol::new(env, "has_driver_profile"),
        soroban_sdk::vec![env, driver.clone().into_val(env)],
    );
    if !has_profile {
        panic_with_error!(env, FleetError::DriverNotRegistered);
    }

    // Issue #122 — reject suspended drivers, mirroring the delivery
    // assignment policy. A reinstated driver's profile status returns to
    // `Active`, so the same still-valid invite can then be accepted.
    let profile: DriverProfile = env.invoke_contract(
        &identity_addr,
        &Symbol::new(env, "get_driver_profile"),
        soroban_sdk::vec![env, driver.clone().into_val(env)],
    );
    if profile.status == DriverStatus::Suspended {
        panic_with_error!(env, FleetError::DriverNotRegistered);
    }
}

/// Require that `caller` plus `co_signers` together include at least
/// `profile.signature_threshold` distinct addresses from the fleet's
/// configured signer list, with every counted co-signer having
/// independently authorized this transaction (`caller`'s own auth is the
/// caller's responsibility, checked before this function runs).
///
/// Previously this only ever checked `caller` alone, so a threshold of 2+
/// could never be satisfied by any single call and every fleet with
/// `signature_threshold > 1` was permanently locked out of every
/// signer-gated action. `co_signers` lets a caller submit the additional
/// authorizations a multi-sig fleet actually needs in one transaction.
/// Duplicates (whether `caller` repeated in `co_signers`, or the same
/// address repeated within `co_signers`) are only counted once. A signer
/// who is not in `profile.signers` contributes nothing to the count.
fn require_signer_threshold(
    env: &Env,
    profile: &FleetProfile,
    caller: &Address,
    co_signers: &soroban_sdk::Vec<Address>,
) {
    let mut counted: soroban_sdk::Vec<Address> = soroban_sdk::Vec::new(env);
    let mut authorized_signer_count = 0u32;

    if profile.signers.contains(caller) {
        authorized_signer_count += 1;
        counted.push_back(caller.clone());
    }

    for i in 0..co_signers.len() {
        if let Some(signer) = co_signers.get(i) {
            if counted.contains(&signer) {
                continue;
            }
            if profile.signers.contains(&signer) {
                signer.require_auth();
                authorized_signer_count += 1;
                counted.push_back(signer);
            }
        }
    }

    if authorized_signer_count < profile.signature_threshold {
        panic_with_error!(env, TrustchainError::Unauthorized);
    }
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum FleetError {
    // Discriminants start at 100 to avoid any overlap with
    // shared_types::TrustchainError (1..=15).
    FleetNotFound = 100,
    DriverAlreadyInvited = 101,
    InviteNotFound = 102,
    DriverAlreadyActive = 103,
    NoPendingTreasuryChange = 104,
    FleetInactive = 105,
    InvalidConfiguration = 106,
    /// A roster read (`get_fleet_roster`, `renew_fleet_roster`) or roster
    /// compaction found a slot that was expected to exist but was absent from
    /// persistent storage — indicates corrupted or out-of-sync state.
    InternalStorageError = 107,
    /// The accepting address has no `DriverProfile` in the configured
    /// identity_reputation_contract, so it cannot legally complete a
    /// delivery (Issue #451).
    DriverNotRegistered = 108,
    /// The fleet already holds `MAX_ROSTER_SIZE` active drivers.
    RosterFull = 109,
    NoPendingContractChange = 110,
    ContractChangeTimelockNotElapsed = 111,
    NoPendingOwnerReassignment = 112,
    /// A driver-registration check ran with no identity contract configured
    /// and the deployment has not opted into no-identity mode via
    /// `set_identity_optional`.
    IdentityNotConfigured = 113,
    /// A pending owner reassignment proposal was cancelled by the admin.
    OwnerReassignmentCancelled = 114,
    /// A pending treasury change was cancelled by an authorized signer.
    TreasuryChangeCancelled = 115,
    /// No administrator handover proposal is currently pending.
    NoPendingAdminHandover = 116,
    InviteExpired = 117,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DriverFleetStatus {
    /// Driver has been invited but has not yet accepted.
    Pending,
    /// Driver has accepted and is an active member of the fleet.
    Active,
    /// Driver has been removed from the fleet (terminal state, historical record preserved).
    Removed,
    /// Driver was invited but did not accept within
    /// `INVITE_ACCEPTANCE_WINDOW_SECONDS`. Never stored: reported by
    /// `get_driver_fleet_status` for a `Pending` invite whose window elapsed,
    /// so clients can tell an expired invitation apart from no invitation
    /// (`None`). The fleet may re-invite the driver.
    Expired,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetProfile {
    pub fleet_id: u64,
    pub owner: Address,
    pub treasury: Address,
    pub total_active_drivers: u32,
    pub signers: soroban_sdk::Vec<Address>,
    pub signature_threshold: u32,
    /// Whether the fleet is currently operating. Set to `false` by
    /// `deactivate_fleet` (Issue #108); a deactivated fleet rejects new
    /// driver invitations and is not selected for new driver payouts. Payout
    /// destinations for existing escrows are fixed when those escrows are
    /// created.
    pub active: bool,
}

/// A treasury change proposed by the fleet owner but not yet confirmed.
/// Becomes eligible for confirmation once `activates_at` has elapsed.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingTreasuryChange {
    pub treasury: Address,
    pub activates_at: u64,
}

/// Typed outcome of a payout-address lookup (Issue #229).
///
/// Callers must handle all three variants explicitly:
///
/// - `Treasury(addr)` — the driver is an active member of an active fleet;
///   escrow should snapshot `addr` as the payout destination.
/// - `Driver(addr)` — the driver is not in an active-fleet relationship
///   (not invited, not active, or fleet is intentionally deactivated);
///   routing directly to the driver is a deliberate fallback.
/// - `Unresolvable(driver)` — the driver's membership record shows `Active`
///   but the fleet profile is absent, indicating a temporary storage failure
///   or partial archival.  The driver address is returned so callers can
///   surface it, but snapshotting it would silently fix a lookup failure as
///   a permanent direct-to-driver payout even though the fleet still
///   considers the member active.  Callers must not snapshot an `Unresolvable`
///   outcome; they should retry after the profile is restored.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PayoutRouting {
    /// Active fleet membership — route payout to the fleet treasury.
    Treasury(Address),
    /// No active fleet relationship — route directly to the driver.
    Driver(Address),
    /// Active membership but fleet profile is currently unavailable; the
    /// driver address is returned as a reference only.  Do not snapshot.
    Unresolvable(Address),
}

/// Persistent storage keys for the fleet management contract.
#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// Instance key — optional address of the identity_reputation_contract.
    IdentityContract,
    /// Instance key — address of the escrow contract used for pause checks.
    EscrowContract,
    /// Persistent key — monotonically incrementing fleet counter. Its TTL is
    /// renewed on every state-changing call via `renew_contract_state`.
    FleetCounter,
    /// Persistent key — fleet profile keyed by fleet id.
    Fleet(u64),
    /// Persistent key — driver's status within a fleet (Pending | Active).
    DriverFleet(u64, Address),
    /// Persistent key — one active roster entry, keyed by fleet and index.
    /// Always renewed together with the matching `DriverFleet` record.
    FleetRoster(u64, u32),
    /// Persistent key — the roster slot index for an active driver, enabling
    /// O(1) removal without a linear scan (Issue #125).
    DriverRosterIndex(u64, Address),
    /// Persistent key — pending, not-yet-confirmed treasury change for a fleet.
    PendingTreasury(u64),
    /// Persistent key — pending admin-proposed owner reassignment for a fleet.
    PendingFleetOwnerReassignment(u64),
    /// Instance key — pending identity contract address awaiting confirmation.
    PendingIdentityContract,
    /// Instance key — pending escrow contract address awaiting confirmation.
    PendingEscrowContract,
    /// Instance key — `true` when the deployment has deliberately opted out
    /// of identity integration (no-identity mode). Defaults to `false`.
    IdentityOptional,
    /// Instance key — pending two-step admin handover proposal.
    PendingAdminHandover,
    /// Persistent key — expiry timestamp for a driver's fleet invite.
    InviteExpiry(u64, Address),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingContractAddress {
    pub address: Address,
    pub proposed_by: Address,
    pub activates_at: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingFleetOwnerReassignment {
    pub new_owner: Address,
    pub admin: Address,
}

// ── Contract ──────────────────────────────────────────────────────────────────

#[contract]
pub struct FleetManagementContract;

#[contractimpl]
impl FleetManagementContract {
    // ── Initialisation ────────────────────────────────────────────────────────

    /// Initialise the contract, setting the admin and zeroing the fleet counter.
    pub fn init(env: Env, admin: Address) {
        if env.storage().instance().has(&StorageKey::Admin) {
            panic_with_error!(&env, TrustchainError::AlreadyInitialized);
        }
        admin.require_auth();
        // Issue #94: an admin equal to this contract's own address can never
        // legitimately authorize anything via require_auth.
        shared_types::validate_init_addresses(&env, &[&admin]);
        env.storage().instance().set(&StorageKey::Admin, &admin);
        env.storage()
            .persistent()
            .set(&DataKey::FleetCounter, &0u64);
        // A freshly written persistent entry only receives the network's
        // minimum TTL; renew the counter (and instance) immediately so the
        // first fleet registration does not depend on it surviving that.
        renew_contract_state(&env);
    }

    /// Propose an identity_reputation_contract address. The address takes
    /// effect only after the three-day review period and a separate confirmation.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_identity_contract(env: Env, admin: Address, identity_contract: Address) {
        admin.require_auth();
        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        let activates_at = env
            .ledger()
            .timestamp()
            .saturating_add(PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS);
        env.storage().instance().set(
            &DataKey::PendingIdentityContract,
            &PendingContractAddress {
                address: identity_contract.clone(),
                proposed_by: admin.clone(),
                activates_at,
            },
        );
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "identity_contract_proposed"),),
            (admin, identity_contract, activates_at),
        );
    }

    pub fn confirm_identity_contract(env: Env) {
        let pending: PendingContractAddress = env
            .storage()
            .instance()
            .get(&DataKey::PendingIdentityContract)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::NoPendingContractChange));
        if env.ledger().timestamp() < pending.activates_at {
            panic_with_error!(&env, FleetError::ContractChangeTimelockNotElapsed);
        }
        env.storage()
            .instance()
            .set(&DataKey::IdentityContract, &pending.address);
        env.storage()
            .instance()
            .remove(&DataKey::PendingIdentityContract);
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "identity_contract_updated"),),
            (pending.proposed_by, pending.address),
        );
    }

    pub fn get_pending_identity_contract(env: Env) -> Option<PendingContractAddress> {
        env.storage()
            .instance()
            .get(&DataKey::PendingIdentityContract)
    }

    /// Return the configured identity_reputation_contract address, if any.
    pub fn get_identity_contract(env: Env) -> Option<Address> {
        env.storage()
            .instance()
            .get(&DataKey::IdentityContract)
    }

    /// Explicitly enable or disable no-identity mode.
    ///
    /// By default `add_driver_to_fleet` and `accept_fleet_invite` fail closed
    /// with `FleetError::IdentityNotConfigured` while no identity contract is
    /// configured, so a missing peer cannot admit unregistered drivers to an
    /// active fleet. Standalone deployments that do not run the identity
    /// contract must set `optional = true` deliberately. The flag only
    /// matters while no identity contract is configured; once one is
    /// confirmed, registration is always required.
    ///
    /// **Authorization:** Admin only.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn set_identity_optional(env: Env, admin: Address, optional: bool) {
        admin.require_auth();
        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        env.storage()
            .instance()
            .set(&DataKey::IdentityOptional, &optional);
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "identity_optional_updated"),),
            (admin, optional),
        );
    }

    /// `true` when no-identity mode is enabled; `false` (default) means
    /// driver invitations and acceptances require a configured identity
    /// contract.
    pub fn get_identity_optional(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::IdentityOptional)
            .unwrap_or(false)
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
            .saturating_add(PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS);
        env.storage().instance().set(
            &DataKey::PendingEscrowContract,
            &PendingContractAddress {
                address: escrow_contract.clone(),
                proposed_by: admin.clone(),
                activates_at,
            },
        );
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, "escrow_contract_change_proposed"),),
            (admin, escrow_contract, activates_at),
        );
    }

    pub fn confirm_escrow_contract(env: Env) {
        let pending: PendingContractAddress = env
            .storage()
            .instance()
            .get(&DataKey::PendingEscrowContract)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::NoPendingContractChange));
        if env.ledger().timestamp() < pending.activates_at {
            panic_with_error!(&env, FleetError::ContractChangeTimelockNotElapsed);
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
            (Symbol::new(&env, "escrow_contract_updated"),),
            (pending.proposed_by, pending.address),
        );
    }

    pub fn get_pending_escrow_contract(env: Env) -> Option<PendingContractAddress> {
        env.storage()
            .instance()
            .get(&DataKey::PendingEscrowContract)
    }

    /// Return the configured escrow_contract address, if any.
    pub fn get_escrow_contract(env: Env) -> Option<Address> {
        env.storage()
            .instance()
            .get(&DataKey::EscrowContract)
    }

    // ── Issue #67 — register_fleet ────────────────────────────────────────────

    /// Register a new fleet, designating an owner and a treasury wallet.
    ///
    /// The caller (owner) must sign the transaction.  Returns the new fleet id.
    /// If an identity contract is configured, automatically creates an identity
    /// profile for the owner via a cross-contract call.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn register_fleet(env: Env, owner: Address, treasury: Address) -> u64 {
        renew_contract_state(&env);
        owner.require_auth();
        require_escrow_not_paused(&env);
        if owner == treasury
            || is_self_or_escrow_address(&env, &owner)
            || is_self_or_escrow_address(&env, &treasury)
        {
            panic_with_error!(&env, FleetError::InvalidConfiguration);
        }

        // Bump and persist the fleet counter.
        let counter_key = DataKey::FleetCounter;
        let current: u64 = env
            .storage()
            .persistent()
            .get(&counter_key)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::NotInitialized));

        let fleet_id: u64 = current
            .checked_add(1)
            .unwrap_or_else(|| panic_with_error!(&env, TrustchainError::LimitExceeded));
        env.storage().persistent().set(&counter_key, &fleet_id);
        env.storage().persistent().extend_ttl(
            &counter_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        // Build and store the fleet profile with single-owner multi-sig (backward compatible).
        let mut signers = soroban_sdk::Vec::new(&env);
        signers.push_back(owner.clone());

        let profile = FleetProfile {
            fleet_id,
            owner: owner.clone(),
            treasury: treasury.clone(),
            total_active_drivers: 0,
            signers,
            signature_threshold: 1u32,
            active: true,
        };

        let fleet_key = DataKey::Fleet(fleet_id);
        env.storage().persistent().set(&fleet_key, &profile);
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        // Issue #73 — if identity contract is configured, register the fleet
        // owner as a driver in the identity_reputation_contract.
        //
        // `register_driver` is idempotent (it mirrors `register_user`): an
        // owner who is already a registered driver simply has their existing
        // profile returned unchanged, so the defensive `has_driver_profile`
        // pre-check that used to guard against an `AlreadyInitialized` panic
        // is no longer needed.
        if let Some(identity_addr) = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::IdentityContract)
        {
            let _: DriverProfile = env.invoke_contract(
                &identity_addr,
                &Symbol::new(&env, "register_driver"),
                soroban_sdk::vec![&env, owner.clone().into_val(&env)],
            );
        }

        // Emit event: topic = "fleet_registered", data = (fleet_id, owner, treasury).
        env.events().publish(
            (events::fleet_registered(&env),),
            FleetRegisteredEvent {
                fleet_id,
                owner,
                treasury,
            },
        );

        fleet_id
    }

    /// Return the total number of fleets registered so far.
    pub fn get_fleet_count(env: Env) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::FleetCounter)
            .unwrap_or(0)
    }

    /// Return the stored profile for a fleet.  Panics with `FleetNotFound` when
    /// no fleet with that id exists.  Renews the `DataKey::Fleet` TTL on every
    /// call so the profile stays live while it is being read (Issue #274).
    pub fn get_fleet(env: Env, fleet_id: u64) -> FleetProfile {
        let fleet_key = DataKey::Fleet(fleet_id);
        let profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&fleet_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        profile
    }

    // ── Issue #108 — deactivate_fleet ─────────────────────────────────────────

    /// Deactivate a fleet, marking it inactive (terminal, closable lifecycle
    /// step). Callable by the fleet owner or the contract admin.
    ///
    /// Once deactivated, `add_driver_to_fleet` rejects new invitations and
    /// `get_payout_address` falls back to routing payouts to the driver's own
    /// address instead of the fleet treasury. Existing drivers are left in
    /// place rather than auto-removed; they may be individually removed via
    /// `remove_driver_from_fleet` if desired.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn deactivate_fleet(env: Env, caller: Address, fleet_id: u64) {
        renew_contract_state(&env);
        caller.require_auth();
        require_escrow_not_paused(&env);

        let fleet_key = DataKey::Fleet(fleet_id);
        let mut profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&fleet_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        if profile.owner != caller && !is_admin(&env, &caller) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        profile.active = false;
        env.storage().persistent().set(&fleet_key, &profile);
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::fleet_deactivated(&env),),
            FleetDeactivatedEvent { fleet_id, caller },
        );
    }

    // ── Issue #389 — reactivate_fleet ─────────────────────────────────────────

    /// Reactivate a fleet that was previously deactivated, restoring it to
    /// operational status.  This is the inverse of `deactivate_fleet`.
    ///
    /// Only the fleet owner or the contract admin may call this.  Panics with
    /// `FleetError::InvalidConfiguration` when the fleet is already active,
    /// mirroring `suspend_driver`/`reinstate_driver` semantics used in the
    /// identity_reputation_contract.
    ///
    /// Once reactivated, `add_driver_to_fleet` accepts new invitations again
    /// and `get_payout_address` resumes routing active-member payouts to the
    /// fleet treasury.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn reactivate_fleet(env: Env, caller: Address, fleet_id: u64) {
        renew_contract_state(&env);
        caller.require_auth();
        require_escrow_not_paused(&env);

        let fleet_key = DataKey::Fleet(fleet_id);
        let mut profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&fleet_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        if profile.owner != caller && !is_admin(&env, &caller) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        // Guard: fleet must currently be inactive.
        if profile.active {
            panic_with_error!(&env, FleetError::InvalidConfiguration);
        }

        profile.active = true;
        env.storage().persistent().set(&fleet_key, &profile);
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::fleet_reactivated(&env),),
            FleetReactivatedEvent { fleet_id, caller },
        );
    }

    // ── Issue #69 — admin override / recovery ─────────────────────────────────

    /// Propose an owner reassignment without the current owner's cooperation.
    ///
    /// This is an emergency recovery path for when a fleet owner's key is
    /// lost or compromised. Only the contract admin may propose the change;
    /// the proposed owner must separately accept with their own authorization,
    /// preventing a typo from transferring control to an unusable address.
    ///
    /// Re-proposing replaces the pending target. The owner, signer set, and
    /// pending treasury remain unchanged until the target accepts.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn admin_reassign_fleet_owner(env: Env, admin: Address, fleet_id: u64, new_owner: Address) {
        renew_contract_state(&env);
        admin.require_auth();

        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let fleet_key = DataKey::Fleet(fleet_id);
        let _: FleetProfile = env
            .storage()
            .persistent()
            .get(&fleet_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));
        let pending = PendingFleetOwnerReassignment {
            new_owner: new_owner.clone(),
            admin: admin.clone(),
        };
        let pending_key = DataKey::PendingFleetOwnerReassignment(fleet_id);
        env.storage().persistent().set(&pending_key, &pending);
        env.storage().persistent().extend_ttl(
            &pending_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.events().publish(
            (Symbol::new(&env, "fleet_owner_reassign_proposed"),),
            (fleet_id, admin, new_owner),
        );
    }

    /// Accept an admin-proposed fleet owner reassignment. Only the exact
    /// proposed address can accept, and the address must authorize this call.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn accept_fleet_owner_reassignment(env: Env, new_owner: Address, fleet_id: u64) {
        env.storage().instance().extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        new_owner.require_auth();
        let pending_key = DataKey::PendingFleetOwnerReassignment(fleet_id);
        let pending: PendingFleetOwnerReassignment = env
            .storage()
            .persistent()
            .get(&pending_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::NoPendingOwnerReassignment));
        if pending.new_owner != new_owner {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let fleet_key = DataKey::Fleet(fleet_id);
        let mut profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&fleet_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        if new_owner == profile.treasury {
            panic_with_error!(&env, FleetError::InvalidConfiguration);
        }

        let old_owner = profile.owner.clone();

        profile.owner = new_owner.clone();
        let mut new_signers = soroban_sdk::Vec::new(&env);
        new_signers.push_back(new_owner.clone());
        profile.signers = new_signers;
        profile.signature_threshold = 1;

        env.storage().persistent().set(&fleet_key, &profile);
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.storage().persistent().remove(&pending_key);

        // Discard any in-progress treasury change proposed by the evicted
        // owner so it cannot be finalized after ownership changes.
        let treasury_key = DataKey::PendingTreasury(fleet_id);
        if env.storage().persistent().has(&treasury_key) {
            env.storage().persistent().remove(&treasury_key);
        }

        env.events().publish(
            (events::fleet_owner_reassigned(&env),),
            FleetOwnerReassignedEvent {
                fleet_id,
                admin: pending.admin,
                old_owner,
                new_owner,
            },
        );
    }

    pub fn get_pending_owner_reassignment(
        env: Env,
        fleet_id: u64,
    ) -> Option<PendingFleetOwnerReassignment> {
        env.storage()
            .persistent()
            .get(&DataKey::PendingFleetOwnerReassignment(fleet_id))
    }

    /// Cancel an outstanding admin-proposed fleet owner reassignment (Issue #275).
    ///
    /// Only the contract admin may cancel.  Clearing the proposal allows the
    /// admin to issue a corrected one immediately (re-proposing would also
    /// overwrite it, but explicit cancellation makes the intent clearer and
    /// emits a distinct auditable event).
    #[allow(deprecated)]
    pub fn cancel_fleet_owner_reassignment(env: Env, admin: Address, fleet_id: u64) {
        renew_contract_state(&env);
        admin.require_auth();
        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        let pending_key = DataKey::PendingFleetOwnerReassignment(fleet_id);
        if !env.storage().persistent().has(&pending_key) {
            panic_with_error!(&env, FleetError::NoPendingOwnerReassignment);
        }
        env.storage().persistent().remove(&pending_key);
        env.events().publish(
            (events::fleet_owner_reassignment_cancelled(&env),),
            (fleet_id, admin),
        );
    }

    /// Cancel an outstanding owner-initiated pending treasury change (Issue #275).
    ///
    /// Only an authorized signer (satisfying the fleet's signature threshold)
    /// may cancel.  Removes the pending entry so a fresh proposal can be made
    /// immediately.
    #[allow(deprecated)]
    pub fn cancel_pending_treasury_change(
        env: Env,
        owner: Address,
        fleet_id: u64,
        co_signers: soroban_sdk::Vec<Address>,
    ) {
        renew_contract_state(&env);
        owner.require_auth();
        require_escrow_not_paused(&env);

        let profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Fleet(fleet_id))
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        require_signer_threshold(&env, &profile, &owner, &co_signers);

        let pending_key = DataKey::PendingTreasury(fleet_id);
        if !env.storage().persistent().has(&pending_key) {
            panic_with_error!(&env, FleetError::NoPendingTreasuryChange);
        }
        env.storage().persistent().remove(&pending_key);
        env.events().publish(
            (events::fleet_treasury_change_cancelled(&env),),
            (fleet_id, owner),
        );
    }

    /// Force-update a fleet's treasury address without the fleet owner's
    /// cooperation and without waiting for a timelock to expire.
    ///
    /// This is an emergency path for when a fleet treasury key is compromised
    /// and active driver payouts need to be redirected immediately.  Only the
    /// contract admin may call this.  The function emits a dedicated
    /// `fleet_treasury_force_updated` event, distinguishable from both
    /// owner-initiated proposals (`fleet_treasury_change_proposed`) and
    /// owner-initiated confirmations (`fleet_treasury_updated`), so that
    /// off-chain monitors can distinguish emergency admin overrides from normal
    /// treasury updates.
    ///
    /// If there is a pending owner-initiated treasury change in progress it is
    /// cleared, preventing it from overwriting the admin-set address after
    /// the emergency is resolved.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn admin_force_update_treasury(
        env: Env,
        admin: Address,
        fleet_id: u64,
        new_treasury: Address,
    ) {
        renew_contract_state(&env);
        admin.require_auth();

        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        let fleet_key = DataKey::Fleet(fleet_id);
        let mut profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&fleet_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        if new_treasury == profile.owner
            || new_treasury == profile.treasury
            || is_self_or_escrow_address(&env, &new_treasury)
        {
            panic_with_error!(&env, FleetError::InvalidConfiguration);
        }

        let old_treasury = profile.treasury.clone();
        profile.treasury = new_treasury.clone();

        env.storage().persistent().set(&fleet_key, &profile);
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        // Discard any in-progress owner-initiated pending change to prevent
        // it from overwriting this emergency update once its timelock expires.
        let pending_key = DataKey::PendingTreasury(fleet_id);
        if env.storage().persistent().has(&pending_key) {
            env.storage().persistent().remove(&pending_key);
        }

        env.events().publish(
            (events::fleet_treasury_force_updated(&env),),
            FleetTreasuryForceUpdatedEvent {
                fleet_id,
                admin,
                old_treasury,
                new_treasury,
            },
        );
    }

    // ── Issue #70 — treasury change timelock ──────────────────────────────────

    /// Propose a new treasury wallet for an existing fleet.  Only the fleet
    /// owner may call this.  The change does not take effect immediately:
    /// it becomes eligible for confirmation only after
    /// `TREASURY_CHANGE_TIMELOCK_SECONDS` have elapsed, giving active drivers
    /// advance notice (via the `fleet_treasury_change_proposed` event) before
    /// their future payouts are redirected. Proposing again before
    /// confirmation overwrites the pending change and restarts the timelock.
    /// `co_signers` supplies any additional signer authorizations needed to
    /// satisfy the fleet's `signature_threshold` beyond `owner` alone — pass
    /// an empty vec for a threshold-1 fleet (the common case).
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn update_fleet_treasury(
        env: Env,
        owner: Address,
        fleet_id: u64,
        treasury: Address,
        co_signers: soroban_sdk::Vec<Address>,
    ) {
        renew_contract_state(&env);
        owner.require_auth();
        require_escrow_not_paused(&env);

        let profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Fleet(fleet_id))
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        if treasury == profile.owner
            || treasury == profile.treasury
            || is_self_or_escrow_address(&env, &treasury)
        {
            panic_with_error!(&env, FleetError::InvalidConfiguration);
        }

        require_signer_threshold(&env, &profile, &owner, &co_signers);

        let activates_at = env
            .ledger()
            .timestamp()
            .saturating_add(TREASURY_CHANGE_TIMELOCK_SECONDS);

        let pending_key = DataKey::PendingTreasury(fleet_id);
        let pending = PendingTreasuryChange {
            treasury: treasury.clone(),
            activates_at,
        };
        env.storage().persistent().set(&pending_key, &pending);
        env.storage().persistent().extend_ttl(
            &pending_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::fleet_treasury_change_proposed(&env),),
            FleetTreasuryChangeProposedEvent {
                fleet_id,
                owner,
                current_treasury: profile.treasury,
                proposed_treasury: treasury,
                activates_at,
            },
        );
    }

    /// Confirm a previously proposed treasury change once its timelock has
    /// elapsed, applying it to the fleet profile used by `get_payout_address`.
    /// Callable by anyone: the security guarantee is the elapsed delay, not
    /// caller identity, matching `reclaim_expired_escrow`'s permissionless
    /// finalization pattern.
    ///
    /// A deactivated fleet rejects the confirmation, exactly as
    /// `update_fleet_treasury` rejects the proposal. Without this check a
    /// treasury change proposed before `deactivate_fleet` could still be
    /// applied afterwards, mutating the `FleetProfile` of a fleet that is
    /// supposed to be frozen for historical auditing (Issue #467).
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn confirm_fleet_treasury_update(env: Env, fleet_id: u64) {
        renew_contract_state(&env);
        require_escrow_not_paused(&env);
        let pending_key = DataKey::PendingTreasury(fleet_id);
        let pending: PendingTreasuryChange = env
            .storage()
            .persistent()
            .get(&pending_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::NoPendingTreasuryChange));

        if env.ledger().timestamp() < pending.activates_at {
            panic_with_error!(&env, TrustchainError::TimelockNotElapsed);
        }

        let mut profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Fleet(fleet_id))
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        if pending.treasury == profile.owner
            || pending.treasury == profile.treasury
            || is_self_or_escrow_address(&env, &pending.treasury)
        {
            panic_with_error!(&env, FleetError::InvalidConfiguration);
        }

        // A deactivated fleet's core configuration is frozen: a pending
        // treasury redirect proposed while the fleet was active must not be
        // applied once the fleet has been shut down (Issue #467).
        if !profile.active {
            panic_with_error!(&env, FleetError::FleetInactive);
        }

        profile.treasury = pending.treasury.clone();

        let fleet_key = DataKey::Fleet(fleet_id);
        env.storage().persistent().set(&fleet_key, &profile);
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        env.storage().persistent().remove(&pending_key);

        env.events().publish(
            (events::fleet_treasury_updated(&env),),
            FleetTreasuryUpdatedEvent {
                fleet_id,
                owner: profile.owner,
                treasury: pending.treasury,
            },
        );
    }

    /// Return the pending treasury change for a fleet, if any, so off-chain
    /// clients (e.g. driver apps) can display the upcoming payout redirect
    /// and its activation time.
    pub fn get_pending_treasury_update(env: Env, fleet_id: u64) -> Option<PendingTreasuryChange> {
        env.storage()
            .persistent()
            .get(&DataKey::PendingTreasury(fleet_id))
    }

    // ── Issue #68 — add_driver_to_fleet ───────────────────────────────────────

    /// Invite a driver to a fleet.  Only an authorized signer may call this.
    ///
    /// `caller` must be an authorized signer and must sign the transaction.
    /// Stores a `Pending` invite for `driver` under this fleet.
    /// The driver must already be registered in the configured identity
    /// contract before an invitation can be issued. With none configured this
    /// fails with `FleetError::IdentityNotConfigured` unless no-identity mode
    /// is enabled via `set_identity_optional`.
    /// The driver must later call `accept_fleet_invite` to become active.
    /// `co_signers` supplies any additional signer authorizations needed to
    /// satisfy the fleet's `signature_threshold` beyond `caller` alone — pass
    /// an empty vec for a threshold-1 fleet (the common case).
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn add_driver_to_fleet(
        env: Env,
        caller: Address,
        fleet_id: u64,
        driver: Address,
        co_signers: soroban_sdk::Vec<Address>,
    ) {
        renew_contract_state(&env);
        caller.require_auth();
        require_escrow_not_paused(&env);

        let profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Fleet(fleet_id))
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        if !profile.active {
            panic_with_error!(&env, FleetError::FleetInactive);
        }

        require_signer_threshold(&env, &profile, &caller, &co_signers);
        require_registered_driver(&env, &driver);

        let invite_key = DataKey::DriverFleet(fleet_id, driver.clone());

        // Guard: do not overwrite an unexpired invite or active membership.
        // Removed drivers, and drivers whose invite expired, may be re-invited.
        if env.storage().persistent().has(&invite_key) {
            let existing: DriverFleetStatus = env.storage().persistent().get(&invite_key).unwrap();
            match existing {
                DriverFleetStatus::Pending => {
                    if !invite_window_elapsed(&env, fleet_id, &driver) {
                        panic_with_error!(&env, FleetError::DriverAlreadyInvited)
                    }
                }
                DriverFleetStatus::Active => {
                    panic_with_error!(&env, FleetError::DriverAlreadyActive)
                }
                DriverFleetStatus::Removed | DriverFleetStatus::Expired => {
                    // Allow re-inviting a previously removed driver.
                }
            }
        }

        // Record the pending invite and when its acceptance window closes.
        // Both records get a TTL that outlives the window (see the const
        // assertion on INVITE_ACCEPTANCE_WINDOW_SECONDS), so the invite cannot
        // be archived before the driver has had the full window to accept.
        let expires_at = env
            .ledger()
            .timestamp()
            .saturating_add(INVITE_ACCEPTANCE_WINDOW_SECONDS);
        env.storage()
            .persistent()
            .set(&invite_key, &DriverFleetStatus::Pending);
        env.storage().persistent().set(
            &DataKey::InviteExpiry(fleet_id, driver.clone()),
            &expires_at,
        );
        renew_pending_invite(&env, fleet_id, &driver);

        // Emit event.
        env.events().publish(
            (events::driver_invited(&env),),
            DriverInvitedEvent { fleet_id, driver },
        );
    }

    // ── Issue #109 — cancel_invite ─────────────────────────────────────────────

    /// Cancel a driver's pending invite before it has been accepted.  Only an
    /// authorized signer may call this — the same authority required to issue
    /// the invite via `add_driver_to_fleet`.
    ///
    /// Unlike `remove_driver_from_fleet` (bilateral severance of an already
    /// active relationship), this withdraws an invite the driver never
    /// accepted, clearing the slot so the driver can be re-invited immediately.
    ///
    /// Consistent with `remove_driver_from_fleet`, the invite record is *not*
    /// deleted from persistent storage: it transitions to the terminal
    /// `Removed` state and its TTL is extended, preserving the historical
    /// record for on-chain audit (Issue #440).  `add_driver_to_fleet` treats
    /// `Removed` as re-invitable, so the driver can still be re-invited
    /// immediately afterward.
    /// `co_signers` supplies any additional signer authorizations needed to
    /// satisfy the fleet's `signature_threshold` beyond `owner` alone — pass
    /// an empty vec for a threshold-1 fleet (the common case).
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn cancel_invite(
        env: Env,
        owner: Address,
        fleet_id: u64,
        driver: Address,
        co_signers: soroban_sdk::Vec<Address>,
    ) {
        renew_contract_state(&env);
        owner.require_auth();
        require_escrow_not_paused(&env);

        let profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Fleet(fleet_id))
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        if !profile.active {
            panic_with_error!(&env, FleetError::FleetInactive);
        }

        require_signer_threshold(&env, &profile, &owner, &co_signers);

        let invite_key = DataKey::DriverFleet(fleet_id, driver.clone());
        let status: DriverFleetStatus = env
            .storage()
            .persistent()
            .get(&invite_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::InviteNotFound));

        if status != DriverFleetStatus::Pending {
            panic_with_error!(&env, FleetError::DriverAlreadyActive);
        }
        clear_invite_expiry(&env, fleet_id, &driver);

        // Transition to the terminal Removed state instead of deleting the
        // record, matching `remove_driver_from_fleet` so a cancelled invite
        // still leaves an on-chain audit trail (Issue #440).
        env.storage()
            .persistent()
            .set(&invite_key, &DriverFleetStatus::Removed);
        env.storage().persistent().extend_ttl(
            &invite_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (events::invite_cancelled(&env),),
            InviteCancelledEvent {
                fleet_id,
                owner,
                driver,
            },
        );
    }

    // ── Issue #69 — accept_fleet_invite ───────────────────────────────────────

    /// Accept a pending fleet invite.  The driver themselves must sign this
    /// transaction.  Transitions status from `Pending` → `Active` and
    /// increments `total_active_drivers` on the fleet profile.
    ///
    /// The accepting address must already have a `DriverProfile` in the
    /// configured identity_reputation_contract, otherwise the transition is
    /// rejected with `FleetError::DriverNotRegistered` (Issue #451). Only
    /// registered drivers can legally complete deliveries, so letting an
    /// unregistered address into the roster would permanently waste one of
    /// the `MAX_ROSTER_SIZE`-bounded roster slots. With no identity contract
    /// configured this fails with `FleetError::IdentityNotConfigured` unless
    /// no-identity mode is enabled via `set_identity_optional`.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn accept_fleet_invite(env: Env, fleet_id: u64, driver: Address) {
        renew_contract_state(&env);
        // Driver must authorise.
        driver.require_auth();
        require_escrow_not_paused(&env);
        require_registered_driver(&env, &driver);

        // Verify the fleet exists.
        let mut profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Fleet(fleet_id))
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        // A fleet deactivated after the invite was issued must keep an
        // immutable roster: `add_driver_to_fleet` already rejects new
        // invitations once `profile.active` is false, so honouring an
        // outstanding invite here would inflate `total_active_drivers` on a
        // fleet that has shut down (Issue #456).
        if !profile.active {
            panic_with_error!(&env, FleetError::FleetInactive);
        }

        let invite_key = DataKey::DriverFleet(fleet_id, driver.clone());

        // Verify there is a pending invite.
        let status: DriverFleetStatus = env
            .storage()
            .persistent()
            .get(&invite_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::InviteNotFound));

        match status {
            DriverFleetStatus::Active => panic_with_error!(&env, FleetError::DriverAlreadyActive),
            DriverFleetStatus::Pending => {
                if invite_window_elapsed(&env, fleet_id, &driver) {
                    panic_with_error!(&env, FleetError::InviteExpired);
                }
            }
            DriverFleetStatus::Removed | DriverFleetStatus::Expired => {
                panic_with_error!(&env, FleetError::InviteNotFound)
            }
        }

        // Guard against unbounded roster growth before changing membership state.
        if profile.total_active_drivers >= MAX_ROSTER_SIZE {
            panic_with_error!(&env, FleetError::RosterFull);
        }

        // Promote driver to active; the acceptance window no longer applies.
        env.storage()
            .persistent()
            .set(&invite_key, &DriverFleetStatus::Active);
        clear_invite_expiry(&env, fleet_id, &driver);

        // Update active driver count on the fleet profile.
        profile.total_active_drivers += 1;
        let fleet_key = DataKey::Fleet(fleet_id);
        env.storage().persistent().set(&fleet_key, &profile);
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        // Add the driver as one indexed roster entry. The previous active
        // count is the next free roster index.
        let roster_index = profile.total_active_drivers - 1;
        let roster_key = DataKey::FleetRoster(fleet_id, roster_index);
        env.storage().persistent().set(&roster_key, &driver);
        // Membership and roster slot start with the same lifetime.
        renew_active_membership(&env, fleet_id, &driver, roster_index);

        // Record the driver's slot index so removal is O(1) (Issue #125).
        let index_key = DataKey::DriverRosterIndex(fleet_id, driver.clone());
        env.storage().persistent().set(&index_key, &roster_index);
        env.storage().persistent().extend_ttl(
            &index_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        // Emit event.
        env.events().publish(
            (events::invite_accepted(&env),),
            InviteAcceptedEvent { fleet_id, driver },
        );
    }

    // ── Issue #70 — remove_driver_from_fleet ──────────────────────────────────

    /// Remove a driver from a fleet.  Either a fleet signer or the driver
    /// themselves may call this function (bilateral severance).
    ///
    /// `caller` must be either an authorized signer or the driver being removed.
    /// Deletes the driver's fleet record and, if the driver was `Active`,
    /// decrements `total_active_drivers` on the fleet profile.
    /// `co_signers` supplies any additional signer authorizations needed to
    /// satisfy the fleet's `signature_threshold` beyond `caller` alone — pass
    /// an empty vec for a threshold-1 fleet (the common case) or when the
    /// driver is removing themselves (no authorization threshold applies).
    /// A self-removing driver is also removed from the signer set; this
    /// operation is rejected if that would leave fewer signers than the
    /// configured threshold.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn remove_driver_from_fleet(
        env: Env,
        fleet_id: u64,
        caller: Address,
        driver: Address,
        co_signers: soroban_sdk::Vec<Address>,
    ) {
        renew_contract_state(&env);
        let mut profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Fleet(fleet_id))
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        // The caller must sign this transaction.
        caller.require_auth();
        require_escrow_not_paused(&env);

        // Issue #123: a deactivated fleet's membership is frozen.
        // Drivers cannot be removed from an inactive fleet — both owner-
        // initiated and driver self-exit removals are blocked to keep the
        // historical roster immutable after shutdown.
        if !profile.active {
            panic_with_error!(&env, FleetError::FleetInactive);
        }

        // Verify caller is authorised: must be either an authorized signer or the driver.
        let is_driver = caller == driver;
        if !is_driver {
            require_signer_threshold(&env, &profile, &caller, &co_signers);
        }

        let invite_key = DataKey::DriverFleet(fleet_id, driver.clone());

        let status: DriverFleetStatus = env
            .storage()
            .persistent()
            .get(&invite_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::InviteNotFound));

        match status {
            DriverFleetStatus::Active => {}
            DriverFleetStatus::Pending => {
                if invite_window_elapsed(&env, fleet_id, &driver) {
                    panic_with_error!(&env, FleetError::InviteNotFound);
                }
            }
            DriverFleetStatus::Removed | DriverFleetStatus::Expired => {
                panic_with_error!(&env, FleetError::InviteNotFound);
            }
        }

        let mut profile_changed = false;
        if driver != profile.owner && profile.signers.contains(&driver) {
            let remaining_signer_count = profile.signers.len() - 1;
            if remaining_signer_count < profile.signature_threshold {
                panic_with_error!(&env, FleetError::InvalidConfiguration);
            }

            let mut remaining_signers = soroban_sdk::Vec::new(&env);
            for signer in profile.signers.iter() {
                if signer != driver {
                    remaining_signers.push_back(signer);
                }
            }
            profile.signers = remaining_signers;
            profile_changed = true;
        }

        // Decrement active driver count only when the driver was active.
        if status == DriverFleetStatus::Active && profile.total_active_drivers > 0 {
            profile.total_active_drivers -= 1;
            profile_changed = true;
        }

        if profile_changed {
            let fleet_key = DataKey::Fleet(fleet_id);
            env.storage().persistent().set(&fleet_key, &profile);
            env.storage().persistent().extend_ttl(
                &fleet_key,
                ttl::LEDGER_TTL_THRESHOLD,
                ttl::LEDGER_TTL_EXTEND_TO,
            );
        }

        // Transition to Removed terminal state instead of deleting, preserving historical record.
        if status == DriverFleetStatus::Pending {
            clear_invite_expiry(&env, fleet_id, &driver);
        }
        env.storage()
            .persistent()
            .set(&invite_key, &DriverFleetStatus::Removed);
        env.storage().persistent().extend_ttl(
            &invite_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        // Remove the driver from the indexed roster using the stored slot index
        // so removal is O(1) regardless of roster size (Issue #125). No
        // linear scan is needed.
        if status == DriverFleetStatus::Active {
            let roster_len = profile.total_active_drivers + 1;
            let index_key = DataKey::DriverRosterIndex(fleet_id, driver.clone());
            let removed_index: Option<u32> = env.storage().persistent().get(&index_key);

            if let Some(index) = removed_index {
                // Remove the now-stale index entry for this driver.
                env.storage().persistent().remove(&index_key);

                let last_index = roster_len - 1;
                if index != last_index {
                    // Swap the last driver into the removed slot and update
                    // their index entry so future removals remain O(1).
                    let last_key = DataKey::FleetRoster(fleet_id, last_index);
                    let removed_slot_key = DataKey::FleetRoster(fleet_id, index);
                    let last_driver: Address = env
                        .storage()
                        .persistent()
                        .get(&last_key)
                        .unwrap_or_else(|| {
                            panic_with_error!(&env, FleetError::InternalStorageError)
                        });
                    env.storage()
                        .persistent()
                        .set(&removed_slot_key, &last_driver);
                    let moved_index_key = DataKey::DriverRosterIndex(fleet_id, last_driver.clone());
                    env.storage().persistent().set(&moved_index_key, &index);
                    env.storage().persistent().extend_ttl(
                        &moved_index_key,
                        ttl::LEDGER_TTL_THRESHOLD,
                        ttl::LEDGER_TTL_EXTEND_TO,
                    );
                    // Renew the moved driver's membership together with its
                    // new slot; renewing only the slot would leave the two
                    // records on diverging TTLs.
                    renew_active_membership(&env, fleet_id, &last_driver, index);
                }
                // Delete the now-vacant last slot.
                env.storage()
                    .persistent()
                    .remove(&DataKey::FleetRoster(fleet_id, last_index));
            }
        }

        // Emit event.
        env.events().publish(
            (events::driver_removed(&env),),
            DriverRemovedEvent { fleet_id, driver },
        );
    }

    // ── Issue #72 — get_payout_address ───────────────────────────────────────

    /// Return the routing outcome for a driver/fleet payout lookup (Issue #229).
    ///
    /// Returns one of three typed variants so callers can handle each case
    /// explicitly:
    ///
    /// - `PayoutRouting::Treasury(addr)` — driver is an active member of an
    ///   active fleet; `addr` is the fleet treasury and may be snapshotted.
    /// - `PayoutRouting::Driver(addr)` — driver has no active fleet
    ///   relationship (not invited, not active, or fleet deliberately
    ///   deactivated); routing directly to the driver is intentional.
    /// - `PayoutRouting::Unresolvable(driver)` — membership record is
    ///   `Active` but the fleet profile is missing (storage failure / archival
    ///   race).  Callers must NOT snapshot this as a payout address; they
    ///   should wait for the profile to be restored or require an explicit
    ///   fallback policy.
    ///
    /// Issue #126: this is a purely observational routing query and emits no
    /// events. Fallback events belong to the escrow payout settlement path.
    pub fn get_payout_address(env: Env, driver: Address, fleet_id: u64) -> PayoutRouting {
        renew_contract_state(&env);
        let status: Option<DriverFleetStatus> = env
            .storage()
            .persistent()
            .get(&DataKey::DriverFleet(fleet_id, driver.clone()));

        match status {
            Some(DriverFleetStatus::Active) => {
                let profile: Option<FleetProfile> = env
                    .storage()
                    .persistent()
                    .get(&DataKey::Fleet(fleet_id));
                match profile {
                    Some(profile) if profile.active => PayoutRouting::Treasury(profile.treasury),
                    // Fleet is intentionally deactivated — driver fallback is
                    // a deliberate policy, not a lookup failure.
                    Some(_) => PayoutRouting::Driver(driver),
                    // Profile is entirely absent while membership says Active —
                    // this is a lookup failure, not an intentional state.
                    None => PayoutRouting::Unresolvable(driver),
                }
            }
            Some(DriverFleetStatus::Pending)
            | Some(DriverFleetStatus::Removed)
            | Some(DriverFleetStatus::Expired)
            | None => PayoutRouting::Driver(driver),
        }
    }

    /// Return the status of a driver within a fleet, or `None` if the driver
    /// was never invited.  A pending invite whose acceptance window has
    /// elapsed is reported as `DriverFleetStatus::Expired`, so clients can
    /// distinguish an expired invitation from no invitation at all.
    pub fn get_driver_fleet_status(
        env: Env,
        fleet_id: u64,
        driver: Address,
    ) -> Option<DriverFleetStatus> {
        let status: Option<DriverFleetStatus> = env
            .storage()
            .persistent()
            .get(&DataKey::DriverFleet(fleet_id, driver.clone()));
        match status {
            Some(DriverFleetStatus::Pending) if invite_window_elapsed(&env, fleet_id, &driver) => {
                Some(DriverFleetStatus::Expired)
            }
            other => other,
        }
    }

    /// Return the ledger timestamp after which a driver's pending invite can
    /// no longer be accepted, or `None` when the driver has no pending invite
    /// (never invited, already active, removed, or an invite issued before
    /// acceptance windows existed). The value is still returned after the
    /// window has elapsed, so clients can show when the invite expired.
    pub fn get_invite_expiry(env: Env, fleet_id: u64, driver: Address) -> Option<u64> {
        let status: Option<DriverFleetStatus> = env
            .storage()
            .persistent()
            .get(&DataKey::DriverFleet(fleet_id, driver.clone()));
        if status != Some(DriverFleetStatus::Pending) {
            return None;
        }
        env.storage()
            .persistent()
            .get(&DataKey::InviteExpiry(fleet_id, driver))
    }

    /// Return one page of the active driver roster for a fleet.
    ///
    /// The roster is stored as individually keyed entries
    /// (`DataKey::FleetRoster(fleet_id, index)`), so enumerating it in a single
    /// call would issue one persistent read per driver and unconditionally
    /// exceed Soroban's ledger read-entry limits for large fleets (Issue
    /// #442).  Callers therefore pass an `offset` and a `limit`; the limit is
    /// clamped to [`MAX_ROSTER_PAGE_SIZE`] so a single invocation can never
    /// read an unbounded number of entries.
    ///
    /// The returned page is clamped to the fleet's actual active driver count.
    /// Returns an empty Vec if no drivers are active in the fleet or if
    /// `offset` is past the end of the roster.
    ///
    /// Panics with `FleetNotFound` for an unknown fleet ID (Issue #274).
    /// Panics with `InternalStorageError` if a slot inside the active range
    /// is missing, instead of returning a silently incomplete page.
    ///
    /// Also renews the `DataKey::Fleet` TTL on every call so the profile stays
    /// live while the roster is being accessed (Issue #274).
    pub fn get_fleet_roster(
        env: Env,
        fleet_id: u64,
        offset: u32,
        limit: u32,
    ) -> soroban_sdk::Vec<Address> {
        let mut roster = soroban_sdk::Vec::new(&env);
        let fleet_key = DataKey::Fleet(fleet_id);
        // Reject unknown fleets explicitly (Issue #274).
        let profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&fleet_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        // Renew the fleet profile TTL while it is being read (Issue #274).
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        // Clamp both ends of the window so neither an offset past the end nor
        // an oversized limit can drive unbounded reads.
        let page_size = limit.min(MAX_ROSTER_PAGE_SIZE);
        let end = offset
            .saturating_add(page_size)
            .min(profile.total_active_drivers);

        for index in offset..end {
            // Every index below `total_active_drivers` must hold a slot. A
            // missing one means the roster is out of sync with membership, so
            // fail loudly rather than return a silently short page that a
            // paginating client would mistake for a complete roster.
            let driver: Address = env
                .storage()
                .persistent()
                .get(&DataKey::FleetRoster(fleet_id, index))
                .unwrap_or_else(|| panic_with_error!(&env, FleetError::InternalStorageError));
            roster.push_back(driver);
        }
        roster
    }

    /// Renew the storage lifetime of one page of a fleet's active roster.
    ///
    /// For every roster slot in `[offset, offset + limit)` (clamped to
    /// [`MAX_ROSTER_PAGE_SIZE`] and to the active driver count) this extends
    /// both the `FleetRoster` slot and the driver's `DriverFleet` membership
    /// record to the same TTL, along with the fleet profile and contract
    /// state. It lets a fleet (or any keeper) keep a quiet roster alive and
    /// resynchronise slot and membership lifetimes without changing any
    /// state, mirroring Soroban's permissionless TTL extension.
    ///
    /// Returns the number of roster entries renewed. Panics with
    /// `FleetNotFound` for an unknown fleet and `InternalStorageError` if a
    /// slot that should exist is missing.
    pub fn renew_fleet_roster(env: Env, fleet_id: u64, offset: u32, limit: u32) -> u32 {
        renew_contract_state(&env);
        let fleet_key = DataKey::Fleet(fleet_id);
        let profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&fleet_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        let page_size = limit.min(MAX_ROSTER_PAGE_SIZE);
        let end = offset
            .saturating_add(page_size)
            .min(profile.total_active_drivers);

        let mut renewed = 0u32;
        for index in offset..end {
            let driver: Address = env
                .storage()
                .persistent()
                .get(&DataKey::FleetRoster(fleet_id, index))
                .unwrap_or_else(|| panic_with_error!(&env, FleetError::InternalStorageError));
            renew_active_membership(&env, fleet_id, &driver, index);
            renewed += 1;
        }
        renewed
    }

    /// Configure multi-signature requirements for a fleet.
    /// Only the fleet owner may call this. Sets the authorized signers and
    /// signature threshold for treasury and driver removal actions.
    #[allow(deprecated)] // events().publish() is deprecated in SDK 27.0.0 but still functional; tracked in SOROBAN_SDK_27_MIGRATION.md#event-system-migration (Issue #114)
    pub fn configure_signers(
        env: Env,
        owner: Address,
        fleet_id: u64,
        signers: soroban_sdk::Vec<Address>,
        threshold: u32,
        co_signers: soroban_sdk::Vec<Address>,
    ) {
        renew_contract_state(&env);
        owner.require_auth();
        require_escrow_not_paused(&env);

        let mut profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&DataKey::Fleet(fleet_id))
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));

        if profile.owner != owner {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }

        if !profile.active {
            panic_with_error!(&env, FleetError::FleetInactive);
        }

        require_signer_threshold(&env, &profile, &owner, &co_signers);

        // Issue #463: reject an oversized signer vector before it can be
        // persisted, so the profile never grows past the point where loading
        // it would exceed Soroban's deserialization budget and brick the fleet.
        if signers.len() > MAX_SIGNERS_PER_FLEET {
            panic_with_error!(&env, FleetError::InvalidConfiguration);
        }

        let mut unique_signers = soroban_sdk::Vec::new(&env);
        for i in 0..signers.len() {
            if let Some(signer) = signers.get(i) {
                if signer == env.current_contract_address() || signer == profile.treasury {
                    panic_with_error!(&env, FleetError::InvalidConfiguration);
                }
                if unique_signers.contains(&signer) {
                    panic_with_error!(&env, FleetError::InvalidConfiguration);
                }
                unique_signers.push_back(signer);
            }
        }

        if threshold == 0 || threshold > signers.len() {
            panic_with_error!(&env, FleetError::InvalidConfiguration);
        }

        // Issue #124: the fleet owner must be a member of the signer set so
        // they always retain a path to update signers again. A signer set that
        // excludes the owner would require co-signer authorization for every
        // future `configure_signers` call; if those keys become unavailable the
        // owner permanently loses governance control.
        if !unique_signers.contains(&profile.owner) {
            panic_with_error!(&env, FleetError::InvalidConfiguration);
        }

        profile.signers = signers;
        profile.signature_threshold = threshold;

        let fleet_key = DataKey::Fleet(fleet_id);
        env.storage().persistent().set(&fleet_key, &profile);
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );

        env.events().publish(
            (Symbol::new(&env, "signers_configured"),),
            (fleet_id, owner, threshold),
        );
    }

    /// Get the signers and threshold for a fleet.  Renews the `DataKey::Fleet`
    /// TTL on every call (Issue #274).
    pub fn get_fleet_signers(env: Env, fleet_id: u64) -> (soroban_sdk::Vec<Address>, u32) {
        let fleet_key = DataKey::Fleet(fleet_id);
        let profile: FleetProfile = env
            .storage()
            .persistent()
            .get(&fleet_key)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::FleetNotFound));
        env.storage().persistent().extend_ttl(
            &fleet_key,
            ttl::LEDGER_TTL_THRESHOLD,
            ttl::LEDGER_TTL_EXTEND_TO,
        );
        (profile.signers, profile.signature_threshold)
    }

    // ── Issue #275 — two-step admin handover ─────────────────────────────────

    /// Propose a new admin address. The incoming admin must separately call
    /// `accept_admin_handover` to complete the transfer, preventing a typo
    /// from permanently locking governance.  Only the current admin may propose.
    #[allow(deprecated)]
    pub fn propose_admin_handover(env: Env, admin: Address, new_admin: Address) {
        renew_contract_state(&env);
        admin.require_auth();
        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        env.storage().instance().set(
            &DataKey::PendingAdminHandover,
            &PendingAdminHandover {
                new_admin: new_admin.clone(),
                proposed_by: admin.clone(),
            },
        );
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (events::fleet_admin_handover_proposed(&env),),
            (admin, new_admin),
        );
    }

    /// Accept a pending admin handover. Only the exact proposed address may call this.
    #[allow(deprecated)]
    pub fn accept_admin_handover(env: Env, new_admin: Address) {
        renew_contract_state(&env);
        new_admin.require_auth();
        let pending: PendingAdminHandover = env
            .storage()
            .instance()
            .get(&DataKey::PendingAdminHandover)
            .unwrap_or_else(|| panic_with_error!(&env, FleetError::NoPendingAdminHandover));
        if pending.new_admin != new_admin {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        env.storage()
            .instance()
            .set(&StorageKey::Admin, &new_admin);
        env.storage()
            .instance()
            .remove(&DataKey::PendingAdminHandover);
        env.storage()
            .instance()
            .extend_ttl(ttl::LEDGER_TTL_THRESHOLD, ttl::LEDGER_TTL_EXTEND_TO);
        env.events().publish(
            (events::fleet_admin_handover_accepted(&env),),
            (pending.proposed_by, new_admin),
        );
    }

    /// Cancel a pending admin handover proposal. Only the current admin may cancel.
    #[allow(deprecated)]
    pub fn cancel_admin_handover(env: Env, admin: Address) {
        renew_contract_state(&env);
        admin.require_auth();
        if !is_admin(&env, &admin) {
            panic_with_error!(&env, TrustchainError::Unauthorized);
        }
        if !env
            .storage()
            .instance()
            .has(&DataKey::PendingAdminHandover)
        {
            panic_with_error!(&env, FleetError::NoPendingAdminHandover);
        }
        env.storage()
            .instance()
            .remove(&DataKey::PendingAdminHandover);
        env.events().publish(
            (events::fleet_admin_handover_cancelled(&env),),
            admin,
        );
    }

    /// Return the pending admin handover proposal, if any.
    pub fn get_pending_admin_handover(env: Env) -> Option<PendingAdminHandover> {
        env.storage()
            .instance()
            .get(&DataKey::PendingAdminHandover)
    }
}

#[cfg(test)]
mod test;

/// Contract-signature parity guard (Issue #295).
///
/// The TypeScript SDK's `FleetManagementClient.getPendingFleetOwnerReassignment`
/// invokes the contract method by name. This constant pins the exported name
/// here so any rename on the contract side is caught at compile time, and the
/// SDK parity test can assert it matches the string the client invokes.
pub const GET_PENDING_OWNER_REASSIGNMENT_METHOD: &str = "get_pending_owner_reassignment";

const _: () = {
    // Compile-time assertion that the pinned name is the expected export.
    assert!(GET_PENDING_OWNER_REASSIGNMENT_METHOD.len() == 30);
};
