use super::*;
use proptest::prelude::*;
use shared_types::TrustchainError;
use soroban_sdk::{
    testutils::{storage::Persistent as _, Address as _, Events, Ledger as _},
    xdr, Address, Env, Symbol, TryFromVal, Val,
};

/// Decode the most recently published event into a (topics, data) pair. SDK 27's
/// `ContractEvents` only exposes the raw XDR form, so it has to be converted back
/// to host values before assertions can be made against it.
fn last_event(env: &Env) -> (soroban_sdk::Vec<Val>, Val) {
    let events = env.events().all();
    let raw = events.events().last().expect("no events emitted").clone();
    let xdr::ContractEventBody::V0(body) = raw.body;
    let mut topics = soroban_sdk::Vec::new(env);
    for topic in body.topics.iter() {
        topics.push_back(Val::try_from_val(env, topic).expect("failed to decode topic"));
    }
    let data = Val::try_from_val(env, &body.data).expect("failed to decode event data");
    (topics, data)
}

/// Assert that the most recently published event's first topic is `expected`.
fn assert_last_topic(env: &Env, expected: &str) {
    let (topics, _) = last_event(env);
    let topic0: Symbol = Symbol::try_from_val(env, &topics.get(0).unwrap()).unwrap();
    assert_eq!(topic0, Symbol::new(env, expected));
}

#[rustfmt::skip]
proptest! {
    #[test] fn reputation_is_bounded(score in any::<u32>(), points in any::<u32>()) {
        prop_assert!(reputation_up(score.min(MAX_REPUTATION), points) <= MAX_REPUTATION);
        prop_assert!(reputation_down(score.min(MAX_REPUTATION), points) <= MAX_REPUTATION);
    }
}

/// Like `setup`, but wires the real delivery and escrow contracts so that the
/// `require_escrow_not_paused` cross-call made by `increase_reputation` /
/// `decrease_reputation` / `award_reputation` resolves. Without this the
/// reputation entry points panic on the very first storage read.
#[allow(clippy::type_complexity)]
fn setup_wired() -> (
    Env,
    Address,
    IdentityReputationContractClient<'static>,
    Address,
    Address,
) {
    let env = Env::default();
    env.mock_all_auths_allowing_non_root_auth();

    let escrow_id = env.register(escrow_contract::EscrowContract, ());
    let delivery_id = env.register(delivery_contract::DeliveryContract, ());
    let identity_id = env.register(IdentityReputationContract, ());

    let admin = Address::generate(&env);
    let token_admin = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(token_admin)
        .address();

    escrow_contract::EscrowContractClient::new(&env, &escrow_id).init(&admin, &token, &0);
    delivery_contract::DeliveryContractClient::new(&env, &delivery_id).init(&admin, &escrow_id);

    let client = IdentityReputationContractClient::new(&env, &identity_id);
    let dispute_contract = Address::generate(&env);
    client.init(&admin, &delivery_id, &dispute_contract);
    (env, admin, client, delivery_id, dispute_contract)
}

fn setup() -> (
    Env,
    Address,
    IdentityReputationContractClient<'static>,
    Address,
    Address,
) {
    let env = Env::default();
    env.mock_all_auths();
    let contract_id = env.register(IdentityReputationContract, ());
    let client = IdentityReputationContractClient::new(&env, &contract_id);
    let admin = Address::generate(&env);
    let delivery_contract = Address::generate(&env);
    let dispute_contract = Address::generate(&env);
    client.init(&admin, &delivery_contract, &dispute_contract);
    (env, admin, client, delivery_contract, dispute_contract)
}

/// Register an additional real delivery contract wired to the same escrow as
/// the one from `setup_wired`. Needed by tests that repoint
/// `DataKey::DeliveryContract`, because `require_escrow_not_paused` resolves
/// through whatever delivery address is currently stored there.
fn new_delivery_contract_on_same_escrow(
    env: &Env,
    admin: &Address,
    delivery_id: &Address,
) -> Address {
    let escrow_addr =
        delivery_contract::DeliveryContractClient::new(env, delivery_id).get_escrow_contract();
    let new_id = env.register(delivery_contract::DeliveryContract, ());
    delivery_contract::DeliveryContractClient::new(env, &new_id).init(admin, &escrow_addr);
    new_id
}

// Task 2 tests: Driver Registration & KYC

#[test]
fn test_register_driver() {
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.address, driver);
    assert_eq!(profile.reputation_score, 50);
    assert_eq!(profile.deliveries_completed, 0);
    assert!(!profile.kyc_verified);
}

#[test]
fn test_register_user_and_get_profile() {
    let (env, _, client, _, _) = setup();
    let user = Address::generate(&env);

    let registered = client.register_user(&user);
    let profile = client.get_user_profile(&user);

    assert_eq!(registered, profile);
    assert_eq!(profile.address, user);
}

#[test]
fn test_register_user_is_idempotent() {
    let (env, _, client, _, _) = setup();
    let user = Address::generate(&env);

    let first = client.register_user(&user);
    let second = client.register_user(&user);

    assert_eq!(first, second);
}

#[test]
fn test_has_driver_profile() {
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);

    assert!(!client.has_driver_profile(&driver));
    client.register_driver(&driver);
    assert!(client.has_driver_profile(&driver));
}

#[test]
fn test_register_driver_is_idempotent() {
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);
    let first = client.register_driver(&driver);

    // A second registration must not panic (mirroring `register_user`) and
    // must not re-baseline the profile: the original record is returned
    // unchanged.
    let second = client.register_driver(&driver);

    assert_eq!(first, second);
    assert_eq!(second.reputation_score, 50);
    assert_eq!(second.deliveries_completed, 0);
    assert_eq!(second.status, shared_types::DriverStatus::Active);
}

#[test]
fn test_kyc_status_update_by_admin() {
    let (env, admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let profile = client.get_driver_profile(&driver);
    assert!(!profile.kyc_verified);

    client.update_driver_kyc_status(&admin, &driver, &true);

    let updated = client.get_driver_profile(&driver);
    assert!(updated.kyc_verified);
    assert_eq!(updated.address, driver);
}

#[test]
fn test_kyc_status_update_unauthorized() {
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let attacker = Address::generate(&env);
    let result = client.try_update_driver_kyc_status(&attacker, &driver, &true);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected non-admin caller to fail with Unauthorized"),
    }
}

// Task 3 tests: Reputation Scoring Logic

#[test]
fn test_increase_reputation_basic() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.increase_reputation(&delivery_contract, &driver, &1u64, &1000u32, &false);
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 55);
}

#[test]
fn test_decrease_reputation_basic() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.decrease_reputation(&delivery_contract, &driver, &1u64, &10u32, &None);
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 40);
}

#[test]
fn test_reputation_cannot_go_below_zero() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.decrease_reputation(&delivery_contract, &driver, &1u64, &200u32, &None);
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 0);
}

#[test]
fn test_reputation_upper_bound() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    for i in 0..20 {
        client.increase_reputation(&delivery_contract, &driver, &(100 + i), &6000u32, &true);
    }
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 100);
}

#[test]
fn test_tier_bronze() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.increase_reputation(&delivery_contract, &driver, &1u64, &1000u32, &false);
    client.decrease_reputation(&delivery_contract, &driver, &2u64, &15u32, &None);
    let tier = client.get_driver_tier(&driver);
    assert_eq!(tier, DriverTier::Bronze);
}

#[test]
fn test_tier_silver() {
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let tier = client.get_driver_tier(&driver);
    assert_eq!(tier, DriverTier::Silver);
}

#[test]
fn test_tier_gold() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    for i in 0..5 {
        client.increase_reputation(&delivery_contract, &driver, &(i as u64), &1000u32, &false);
    }
    let tier = client.get_driver_tier(&driver);
    assert_eq!(tier, DriverTier::Gold);
}

#[test]
fn test_tier_boundary_exact() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    for i in 0..5 {
        client.increase_reputation(&delivery_contract, &driver, &(i as u64), &1000u32, &false);
    }
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 75);
    let tier = client.get_driver_tier(&driver);
    assert_eq!(tier, DriverTier::Gold);
}

// ── Issue #240: named Silver threshold + initial score, boundary coverage ───

/// Register `driver` and move its reputation to exactly `target` through the
/// public increase/decrease entry points, so tier assertions run against a
/// real on-ledger score rather than a hand-set field.
fn drive_score_to(
    client: &IdentityReputationContractClient<'_>,
    authorized: &Address,
    driver: &Address,
    target: u32,
) {
    client.register_driver(driver);
    let start = client.get_driver_profile(driver).reputation_score;
    if target >= start {
        // +5 per light, non-fragile delivery; overshoot then trim the excess.
        let mut score = start;
        let mut delivery_id: u64 = 1000;
        while score < target {
            client.increase_reputation(authorized, driver, &delivery_id, &1000u32, &false);
            delivery_id += 1;
            score += 5;
        }
        if score > target {
            client.decrease_reputation(authorized, driver, &delivery_id, &(score - target), &None);
        }
    } else {
        client.decrease_reputation(authorized, driver, &999u64, &(start - target), &None);
    }
    assert_eq!(
        client.get_driver_profile(driver).reputation_score,
        target,
        "helper failed to reach exact target score"
    );
}

#[test]
fn test_tier_boundary_49_is_bronze() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    drive_score_to(&client, &delivery_contract, &driver, 49);
    assert_eq!(client.get_driver_tier(&driver), DriverTier::Bronze);
}

#[test]
fn test_tier_boundary_50_is_silver() {
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    // 50 is exactly SILVER_TIER_THRESHOLD and also the seeded starting score.
    assert_eq!(client.get_driver_profile(&driver).reputation_score, 50);
    assert_eq!(client.get_driver_tier(&driver), DriverTier::Silver);
}

#[test]
fn test_tier_boundary_74_is_silver() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    drive_score_to(&client, &delivery_contract, &driver, 74);
    assert_eq!(client.get_driver_tier(&driver), DriverTier::Silver);
}

#[test]
fn test_tier_boundary_75_is_gold() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    drive_score_to(&client, &delivery_contract, &driver, 75);
    assert_eq!(client.get_driver_tier(&driver), DriverTier::Gold);
}

#[test]
fn test_newly_registered_driver_starts_silver() {
    // Documents the intended policy: INITIAL_REPUTATION_SCORE is derived from
    // SILVER_TIER_THRESHOLD, so a driver is Silver the instant they register.
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    assert_eq!(client.get_driver_tier(&driver), DriverTier::Silver);
}

#[test]
fn test_tier_edge_score_zero_is_bronze() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    drive_score_to(&client, &delivery_contract, &driver, 0);
    assert_eq!(client.get_driver_tier(&driver), DriverTier::Bronze);
}

#[test]
fn test_tier_edge_score_max_is_gold() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    drive_score_to(&client, &delivery_contract, &driver, 100);
    assert_eq!(client.get_driver_tier(&driver), DriverTier::Gold);
}

#[test]
fn test_enterprise_eligibility_agrees_with_tier_at_gold_boundary() {
    let (env, _, client, delivery_contract, _) = setup_wired();

    let below = Address::generate(&env);
    drive_score_to(&client, &delivery_contract, &below, 74);
    assert_eq!(client.get_driver_tier(&below), DriverTier::Silver);
    assert!(!client.is_eligible_for_enterprise(&below));

    let at = Address::generate(&env);
    drive_score_to(&client, &delivery_contract, &at, 75);
    assert_eq!(client.get_driver_tier(&at), DriverTier::Gold);
    assert!(client.is_eligible_for_enterprise(&at));
}

#[test]
fn test_get_driver_tier_rejects_unregistered_driver() {
    let (env, _, client, _, _) = setup();
    let unregistered = Address::generate(&env);
    let result = client.try_get_driver_tier(&unregistered);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::ProviderNotFound.into()),
        _ => panic!("Expected get_driver_tier on an unregistered driver to fail"),
    }
}

#[test]
fn test_reputation_accumulation() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    for i in 0..10 {
        client.increase_reputation(&delivery_contract, &driver, &(i as u64), &1000u32, &false);
    }
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 100);
}

#[test]
fn test_reputation_deduction_sequence() {
    let (env, _, client, delivery_contract, dispute_contract) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.increase_reputation(&delivery_contract, &driver, &1u64, &6000u32, &true);
    client.decrease_reputation(&dispute_contract, &driver, &1u64, &3u32, &None);
    client.increase_reputation(&delivery_contract, &driver, &2u64, &1000u32, &false);
    client.decrease_reputation(&dispute_contract, &driver, &2u64, &7u32, &None);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 55);
}

// Configurable reputation scoring

#[test]
fn test_reputation_config_defaults() {
    let (_env, _, client, _, _) = setup();

    let config = client.get_reputation_config();
    assert_eq!(config.base_points, 5);
    assert_eq!(config.heavy_cargo_points, 3);
    assert_eq!(config.fragile_points, 2);
}

#[test]
fn test_admin_configured_points_take_effect() {
    let (env, admin, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.set_reputation_config(
        &admin,
        &ReputationConfig {
            base_points: 1,
            heavy_cargo_points: 6,
            fragile_points: 4,
        },
    );

    client.increase_reputation(&delivery_contract, &driver, &1u64, &6000u32, &true);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 61);
}

#[test]
fn test_set_reputation_config_unauthorized() {
    let (env, _, client, _, _) = setup();
    let attacker = Address::generate(&env);

    let result = client.try_set_reputation_config(
        &attacker,
        &ReputationConfig {
            base_points: 50,
            heavy_cargo_points: 0,
            fragile_points: 0,
        },
    );
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected non-admin caller to fail with Unauthorized"),
    }
}

// Cross-contract wiring updates

#[test]
fn test_init_stores_cross_contract_addresses() {
    let (env, _, client, delivery_contract, dispute_contract) = setup();

    assert_eq!(client.get_delivery_contract(), delivery_contract);
    assert_eq!(client.get_dispute_contract(), dispute_contract);
}

#[test]
fn test_get_dispute_contract_before_init_returns_not_initialized() {
    let env = Env::default();
    env.mock_all_auths();
    let contract_id = env.register(IdentityReputationContract, ());
    let client = IdentityReputationContractClient::new(&env, &contract_id);

    let result = client.try_get_dispute_contract();
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::NotInitialized.into()),
        _ => panic!("Expected NotInitialized before configuring the dispute contract"),
    }
}

#[test]
fn test_dispute_contract_getter_round_trip_and_unauthorized_setter() {
    let (env, admin, client, _, _) = setup();
    let dispute_contract = Address::generate(&env);

    let attacker = Address::generate(&env);
    let result = client.try_set_dispute_contract(&attacker, &dispute_contract);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected Unauthorized from non-admin setter"),
    }

    client.set_dispute_contract(&admin, &dispute_contract);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_dispute_contract();
    assert_eq!(client.get_dispute_contract(), dispute_contract);
}

#[test]
fn test_admin_can_repoint_cross_contracts() {
    let (env, admin, client, delivery_id, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    // The pause guard resolves through the currently stored delivery
    // contract, so the replacement must be a real delivery contract wired to
    // the same escrow.
    let new_delivery_contract = new_delivery_contract_on_same_escrow(&env, &admin, &delivery_id);
    let new_dispute_contract = Address::generate(&env);
    client.set_delivery_contract(&admin, &new_delivery_contract);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_delivery_contract();
    client.set_dispute_contract(&admin, &new_dispute_contract);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_dispute_contract();
    // Repointing the canonical addresses doesn't implicitly authorize them —
    // the allowlist is a separate, explicitly-managed mechanism (see init's
    // comment on why it exists) so they must be authorized here too.
    client.set_authorized_contract(&admin, &new_delivery_contract, &true);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_authorized_contract(&new_delivery_contract);
    client.set_authorized_contract(&admin, &new_dispute_contract, &true);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_authorized_contract(&new_dispute_contract);

    assert_eq!(client.get_delivery_contract(), new_delivery_contract);
    assert_eq!(client.get_dispute_contract(), new_dispute_contract);

    client.increase_reputation(&new_delivery_contract, &driver, &1u64, &1000u32, &false);
    client.decrease_reputation(&new_dispute_contract, &driver, &1u64, &2u32, &None);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 53);
}

// ── Admin setter observability (Issue #465) ─────────────────────────────────

/// set_authorized_contract must publish `authorized_contract_updated` so a
/// compromised admin key can't silently whitelist a malicious contract.
#[test]
fn test_set_authorized_contract_publishes_event() {
    let (env, admin, client, _, _) = setup();
    let target = Address::generate(&env);

    client.set_authorized_contract(&admin, &target, &true);
    assert_last_topic(&env, "authorized_contract_updated");
}

/// set_delivery_contract must publish `delivery_contract_updated`.
#[test]
fn test_set_delivery_contract_publishes_event() {
    let (env, admin, client, _, _) = setup();
    let new_contract = Address::generate(&env);

    client.set_delivery_contract(&admin, &new_contract);

    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );

    client.confirm_delivery_contract();
    assert_last_topic(&env, "delivery_contract_updated");
}

/// set_dispute_contract must publish `dispute_contract_updated`.
#[test]
fn test_set_dispute_contract_publishes_event() {
    let (env, admin, client, _, _) = setup();
    let new_contract = Address::generate(&env);

    client.set_dispute_contract(&admin, &new_contract);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_dispute_contract();
    assert_last_topic(&env, "dispute_contract_updated");
}

/// set_reputation_config must publish `reputation_config_updated`.
#[test]
fn test_set_reputation_config_publishes_event() {
    let (env, admin, client, _, _) = setup();

    client.set_reputation_config(
        &admin,
        &ReputationConfig {
            base_points: 7,
            heavy_cargo_points: 4,
            fragile_points: 3,
        },
    );
    assert_last_topic(&env, "reputation_config_updated");
}

// ── AuthorizedContract allowlist tests ──────────────────────────────────────

/// is_authorized_contract returns true for the two contracts registered by
/// initialize and false for an unknown address.
#[test]
fn test_is_authorized_contract_after_initialize() {
    let (env, _, client, delivery_contract, dispute_contract) = setup();
    let stranger = Address::generate(&env);

    assert!(client.is_authorized_contract(&delivery_contract));
    assert!(client.is_authorized_contract(&dispute_contract));
    assert!(!client.is_authorized_contract(&stranger));
}

/// set_authorized_contract(true) adds a new address to the allowlist and that
/// address can subsequently call increase_reputation / decrease_reputation.
#[test]
fn test_authorized_third_contract_can_update_reputation() {
    let (env, admin, client, _, _) = setup_wired();
    let third_contract = Address::generate(&env);
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    // Not yet authorized — should fail.
    let result = client.try_increase_reputation(&third_contract, &driver, &1u64, &1000u32, &false);
    assert!(result.is_err(), "un-authorized caller must be rejected");

    // Grant authorization.
    client.set_authorized_contract(&admin, &third_contract, &true);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_authorized_contract(&third_contract);
    assert!(client.is_authorized_contract(&third_contract));

    // Now both directions should succeed.
    client.increase_reputation(&third_contract, &driver, &1u64, &1000u32, &false);
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 55);

    client.decrease_reputation(&third_contract, &driver, &1u64, &5u32, &None);
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 50);
}

/// Confirming a delivery peer rotation revokes the superseded caller; any
/// subsequent reputation call from that address must be rejected without any
/// manual allowlist bookkeeping.
#[test]
fn test_deauthorized_caller_is_rejected() {
    let (env, admin, client, delivery_id, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    // Repoint to a real replacement delivery contract (the pause guard
    // resolves through the stored delivery address). Confirmation must revoke
    // the superseded original automatically.
    let new_delivery_contract = new_delivery_contract_on_same_escrow(&env, &admin, &delivery_id);
    client.set_delivery_contract(&admin, &new_delivery_contract);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_delivery_contract();

    assert!(client.is_authorized_contract(&new_delivery_contract));
    assert!(!client.is_authorized_contract(&delivery_id));

    let result = client.try_increase_reputation(&delivery_id, &driver, &1u64, &1000u32, &false);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected the superseded delivery contract to fail with Unauthorized"),
    }
}

// ── Issue #117: peer rotation keeps authorization in sync ───────────────────

/// Rotating the delivery peer must atomically move the AuthorizedContract
/// flag: the new peer is authorized for increase/decrease/award, the retired
/// peer is rejected with `Unauthorized` on all three.
#[test]
fn test_delivery_rotation_moves_authorization() {
    let (env, admin, client, old_delivery, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let new_delivery = new_delivery_contract_on_same_escrow(&env, &admin, &old_delivery);
    client.set_delivery_contract(&admin, &new_delivery);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_delivery_contract();

    // Allowlist agrees with the active peer address.
    assert!(client.is_authorized_contract(&new_delivery));
    assert!(!client.is_authorized_contract(&old_delivery));

    // New peer can drive every reputation entry point.
    client.increase_reputation(&new_delivery, &driver, &1u64, &1000u32, &false);
    client.decrease_reputation(&new_delivery, &driver, &2u64, &2u32, &None);
    client.award_reputation(&new_delivery, &driver, &3u32);
    assert_eq!(client.get_driver_profile(&driver).reputation_score, 56);

    // Retired peer is rejected on every reputation entry point.
    let inc = client.try_increase_reputation(&old_delivery, &driver, &2u64, &1000u32, &false);
    match inc {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected retired delivery peer to fail increase_reputation"),
    }
    let dec = client.try_decrease_reputation(&old_delivery, &driver, &3u64, &5u32, &None);
    match dec {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected retired delivery peer to fail decrease_reputation"),
    }
    let award = client.try_award_reputation(&old_delivery, &driver, &5u32);
    match award {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected retired delivery peer to fail award_reputation"),
    }
}

/// Rotating the dispute peer must likewise move the AuthorizedContract flag:
/// the new peer is authorized for increase/decrease/award, the retired peer is
/// rejected with `Unauthorized` on all three.
#[test]
fn test_dispute_rotation_moves_authorization() {
    let (env, admin, client, _, old_dispute) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let new_dispute = Address::generate(&env);
    client.set_dispute_contract(&admin, &new_dispute);
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_dispute_contract();

    // Allowlist agrees with the active peer address.
    assert!(client.is_authorized_contract(&new_dispute));
    assert!(!client.is_authorized_contract(&old_dispute));

    // New peer can drive every reputation entry point.
    client.increase_reputation(&new_dispute, &driver, &1u64, &1000u32, &false);
    client.decrease_reputation(&new_dispute, &driver, &2u64, &2u32, &None);
    client.award_reputation(&new_dispute, &driver, &3u32);
    assert_eq!(client.get_driver_profile(&driver).reputation_score, 56);

    // Retired peer is rejected on every reputation entry point.
    let inc = client.try_increase_reputation(&old_dispute, &driver, &2u64, &1000u32, &false);
    match inc {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected retired dispute peer to fail increase_reputation"),
    }
    let dec = client.try_decrease_reputation(&old_dispute, &driver, &3u64, &5u32, &None);
    match dec {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected retired dispute peer to fail decrease_reputation"),
    }
    let award = client.try_award_reputation(&old_dispute, &driver, &5u32);
    match award {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected retired dispute peer to fail award_reputation"),
    }
}

/// A pending delivery proposal that has not been confirmed must not touch the
/// allowlist: the current peer stays authorized and the proposed peer stays
/// unauthorized until `confirm_delivery_contract` runs.
#[test]
fn test_pending_delivery_proposal_does_not_change_authorization() {
    let (env, admin, client, old_delivery, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let new_delivery = new_delivery_contract_on_same_escrow(&env, &admin, &old_delivery);
    client.set_delivery_contract(&admin, &new_delivery);

    // Proposal alone leaves the allowlist untouched.
    assert!(client.is_authorized_contract(&old_delivery));
    assert!(!client.is_authorized_contract(&new_delivery));

    // The proposed peer cannot write reputation yet.
    let result =
        client.try_increase_reputation(&new_delivery, &driver, &1u64, &1000u32, &false);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected unconfirmed delivery peer to fail with Unauthorized"),
    }

    // The still-active peer keeps working.
    client.increase_reputation(&old_delivery, &driver, &1u64, &1000u32, &false);
    assert_eq!(client.get_driver_profile(&driver).reputation_score, 55);
}

#[test]
fn test_set_cross_contracts_unauthorized() {
    let (env, _, client, _, _) = setup();
    let attacker = Address::generate(&env);
    let new_contract = Address::generate(&env);

    let result = client.try_set_delivery_contract(&attacker, &new_contract);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected non-admin caller to fail with Unauthorized"),
    }

    let result = client.try_set_dispute_contract(&attacker, &new_contract);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected non-admin caller to fail with Unauthorized"),
    }
}

#[test]
fn test_deauthorized_delivery_contract_rejected_for_reputation_calls() {
    let (env, admin, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    // Confirm delivery_contract is currently authorized and can call.
    client.increase_reputation(&delivery_contract, &driver, &1u64, &1000u32, &false);

    // Revoke delivery_contract's authorization.
    client.set_authorized_contract(&admin, &delivery_contract, &false);
    assert!(!client.is_authorized_contract(&delivery_contract));

    // After revocation both reputation functions must reject it.
    let inc_result =
        client.try_increase_reputation(&delivery_contract, &driver, &2u64, &1000u32, &false);
    match inc_result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected de-authorized increase_reputation to fail with Unauthorized"),
    }

    let dec_result =
        client.try_decrease_reputation(&delivery_contract, &driver, &1u64, &5u32, &None);
    match dec_result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected de-authorized decrease_reputation to fail with Unauthorized"),
    }
}

/// A non-admin address must not be able to call set_authorized_contract.
#[test]
fn test_set_authorized_contract_requires_admin() {
    let (env, _, client, _, _) = setup();
    let attacker = Address::generate(&env);
    let target = Address::generate(&env);

    let result = client.try_set_authorized_contract(&attacker, &target, &true);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected non-admin set_authorized_contract to fail with Unauthorized"),
    }
}

/// An address that was never authorized cannot call increase_reputation.
#[test]
fn test_unauthorized_caller_cannot_increase_reputation() {
    let (env, _, client, _, _) = setup_wired();
    let random = Address::generate(&env);
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let result = client.try_increase_reputation(&random, &driver, &1u64, &1000u32, &false);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected unauthorized increase_reputation to fail with Unauthorized"),
    }
}

/// An address that was never authorized cannot call decrease_reputation.
#[test]
fn test_unauthorized_caller_cannot_decrease_reputation() {
    let (env, _, client, _, _) = setup_wired();
    let random = Address::generate(&env);
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let result = client.try_decrease_reputation(&random, &driver, &1u64, &5u32, &None);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected unauthorized decrease_reputation to fail with Unauthorized"),
    }
}

// ── FLAT REPUTATION AWARD (Issue #207) ───────────────────────────────────────

/// `award_reputation` adds a flat point value without deriving it from cargo
/// attributes and without incrementing `deliveries_completed`.
#[test]
fn test_award_reputation_is_flat_and_not_a_completion() {
    let (env, _, client, _, dispute_contract) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.award_reputation(&dispute_contract, &driver, &5u32);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 55);
    assert_eq!(profile.deliveries_completed, 0);
}

/// A flat award is still capped at `MAX_REPUTATION` (100).
#[test]
fn test_award_reputation_respects_upper_bound() {
    let (env, _, client, _, dispute_contract) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    for _ in 0..20 {
        client.award_reputation(&dispute_contract, &driver, &10u32);
    }

    assert_eq!(client.get_driver_profile(&driver).reputation_score, 100);
}

/// Only an allowlisted contract may call `award_reputation`.
#[test]
fn test_unauthorized_caller_cannot_award_reputation() {
    let (env, _, client, _, _) = setup_wired();
    let random = Address::generate(&env);
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let result = client.try_award_reputation(&random, &driver, &5u32);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected unauthorized award_reputation to fail with Unauthorized"),
    }
}

#[test]
fn test_init_already_initialized_rejected() {
    let env = Env::default();
    env.mock_all_auths();
    let contract_id = env.register(IdentityReputationContract, ());
    let client = IdentityReputationContractClient::new(&env, &contract_id);
    let admin = Address::generate(&env);
    let delivery_contract = Address::generate(&env);
    let dispute_contract = Address::generate(&env);

    client.init(&admin, &delivery_contract, &dispute_contract);

    let admin2 = Address::generate(&env);
    let result = client.try_init(&admin2, &delivery_contract, &dispute_contract);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::AlreadyInitialized.into()),
        _ => panic!("Expected AlreadyInitialized error"),
    }
}

// Issue #107: previously-untested public functions

#[test]
fn test_get_admin_returns_configured_admin() {
    let (_env, admin, client, _, _) = setup();
    assert_eq!(client.get_admin(), admin);
}

#[test]
fn test_set_and_is_authorized_contract_roundtrip() {
    let (env, admin, client, _, _) = setup();
    let contract_addr = Address::generate(&env);

    assert!(!client.is_authorized_contract(&contract_addr));

    client.set_authorized_contract(&admin, &contract_addr, &true);
    // Grant is pending until the timelock elapses.
    assert!(!client.is_authorized_contract(&contract_addr));
    env.ledger().set_timestamp(
        env.ledger().timestamp() + shared_types::PEER_CONTRACT_CHANGE_TIMELOCK_SECONDS,
    );
    client.confirm_authorized_contract(&contract_addr);
    assert!(client.is_authorized_contract(&contract_addr));

    client.set_authorized_contract(&admin, &contract_addr, &false);
    assert!(!client.is_authorized_contract(&contract_addr));
}

#[test]
fn test_is_eligible_for_enterprise_below_threshold() {
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    // Freshly registered drivers start at 50, below the 75 threshold.
    assert!(!client.is_eligible_for_enterprise(&driver));
}

#[test]
fn test_is_eligible_for_enterprise_at_threshold() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    for i in 0..5 {
        client.increase_reputation(&delivery_contract, &driver, &(i as u64), &1000u32, &false);
    }
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 75);
    assert!(client.is_eligible_for_enterprise(&driver));
}

#[test]
fn test_is_eligible_for_enterprise_above_threshold() {
    let (env, _, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    for i in 0..6 {
        client.increase_reputation(&delivery_contract, &driver, &(i as u64), &1000u32, &false);
    }
    let profile = client.get_driver_profile(&driver);
    assert!(profile.reputation_score > 75);
    assert!(client.is_eligible_for_enterprise(&driver));
}

// ── Issue #289: driver suspension / reinstatement lifecycle ─────────────────

/// A freshly registered driver starts with `DriverStatus::Active`.
#[test]
fn test_registered_driver_status_is_active() {
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.status, shared_types::DriverStatus::Active);
    assert!(!client.is_driver_suspended(&driver));
}

/// Admin can suspend a registered driver; profile is preserved.
#[test]
fn test_admin_can_suspend_driver() {
    let (env, admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.suspend_driver(&admin, &driver);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.status, shared_types::DriverStatus::Suspended);
    assert!(client.is_driver_suspended(&driver));
}

#[test]
fn test_authorized_contract_can_suspend_driver() {
    let (env, admin, client, _, dispute_contract) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.suspend_driver(&dispute_contract, &driver);

    assert!(client.is_driver_suspended(&driver));
    client.reinstate_driver(&admin, &driver);
    assert!(!client.is_driver_suspended(&driver));
}

/// Admin can reinstate a suspended driver; status returns to Active.
#[test]
fn test_admin_can_reinstate_suspended_driver() {
    let (env, admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.suspend_driver(&admin, &driver);
    assert!(client.is_driver_suspended(&driver));

    client.reinstate_driver(&admin, &driver);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.status, shared_types::DriverStatus::Active);
    assert!(!client.is_driver_suspended(&driver));
}

/// Non-admin cannot suspend a driver.
#[test]
fn test_non_admin_cannot_suspend_driver() {
    let (env, _, client, _, _) = setup();
    let driver = Address::generate(&env);
    let attacker = Address::generate(&env);
    client.register_driver(&driver);

    let result = client.try_suspend_driver(&attacker, &driver);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected Unauthorized for non-admin suspend attempt"),
    }
    // Profile untouched — still active.
    assert!(!client.is_driver_suspended(&driver));
}

/// Non-admin cannot reinstate a driver.
#[test]
fn test_non_admin_cannot_reinstate_driver() {
    let (env, admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    let attacker = Address::generate(&env);
    client.register_driver(&driver);
    client.suspend_driver(&admin, &driver);

    let result = client.try_reinstate_driver(&attacker, &driver);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::Unauthorized.into()),
        _ => panic!("Expected Unauthorized for non-admin reinstate attempt"),
    }
    // Still suspended.
    assert!(client.is_driver_suspended(&driver));
}

/// Issue #458: KYC moderation is identity data, not escrow lifecycle state, so
/// `update_driver_kyc_status` must stay administrable while the escrow protocol
/// is paused.
#[test]
fn test_update_driver_kyc_status_allowed_while_escrow_paused() {
    let (env, admin, client, delivery_id, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    assert!(!client.get_driver_profile(&driver).kyc_verified);

    // Pause the escrow protocol via the delivery contract's escrow address.
    let escrow_addr =
        delivery_contract::DeliveryContractClient::new(&env, &delivery_id).get_escrow_contract();
    let escrow_client = escrow_contract::EscrowContractClient::new(&env, &escrow_addr);
    escrow_client.set_paused(&admin, &true);
    assert!(escrow_client.is_paused());

    // Must succeed despite the pause.
    client.update_driver_kyc_status(&admin, &driver, &true);
    assert!(client.get_driver_profile(&driver).kyc_verified);

    // And the reversal works just as well.
    client.update_driver_kyc_status(&admin, &driver, &false);
    assert!(!client.get_driver_profile(&driver).kyc_verified);
}

/// Issue #458 scope check: removing the pause guard from
/// `update_driver_kyc_status` must not loosen the escrow-coupled entry points —
/// reputation adjustments stay rejected while the escrow is paused.
#[test]
fn test_increase_reputation_still_rejected_while_escrow_paused() {
    let (env, admin, client, delivery_id, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let escrow_addr =
        delivery_contract::DeliveryContractClient::new(&env, &delivery_id).get_escrow_contract();
    let escrow_client = escrow_contract::EscrowContractClient::new(&env, &escrow_addr);
    escrow_client.set_paused(&admin, &true);

    let result = client.try_increase_reputation(&delivery_id, &driver, &1u64, &1000u32, &false);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::ProtocolPaused.into()),
        _ => panic!("Expected TrustchainError::ProtocolPaused"),
    }
}

/// Suspension preserves reputation score, deliveries_completed, and kyc_verified.
#[test]
fn test_suspension_preserves_driver_history() {
    let (env, admin, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    // Build up some history.
    client.update_driver_kyc_status(&admin, &driver, &true);
    client.increase_reputation(&delivery_contract, &driver, &1u64, &6000u32, &true);
    client.increase_reputation(&delivery_contract, &driver, &2u64, &1000u32, &false);

    let before = client.get_driver_profile(&driver);
    assert_eq!(before.kyc_verified, true);
    assert_eq!(before.deliveries_completed, 2);
    assert!(before.reputation_score > 50);

    client.suspend_driver(&admin, &driver);

    let after = client.get_driver_profile(&driver);
    // History unchanged.
    assert_eq!(after.kyc_verified, before.kyc_verified);
    assert_eq!(after.deliveries_completed, before.deliveries_completed);
    assert_eq!(after.reputation_score, before.reputation_score);
    assert_eq!(after.registered_at, before.registered_at);
    // Only status changed.
    assert_eq!(after.status, shared_types::DriverStatus::Suspended);
}

/// A suspended driver cannot re-register to reset their profile —
/// `register_driver` is idempotent and returns the existing (suspended)
/// profile unchanged, so the score-reset attack stays blocked even though
/// re-registration no longer panics.
#[test]
fn test_suspended_driver_cannot_reset_via_reregistration() {
    let (env, admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    client.suspend_driver(&admin, &driver);

    let profile = client.register_driver(&driver);

    // Profile unchanged: still suspended, score not reset, no new baseline.
    assert_eq!(profile.status, shared_types::DriverStatus::Suspended);
    assert_eq!(profile.reputation_score, 50);
    assert_eq!(profile.deliveries_completed, 0);
    assert!(client.is_driver_suspended(&driver));
}

/// Suspending an already-suspended driver returns `InvalidState`.
#[test]
fn test_double_suspend_returns_invalid_state() {
    let (env, admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    client.suspend_driver(&admin, &driver);

    let result = client.try_suspend_driver(&admin, &driver);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::InvalidState.into()),
        _ => panic!("Expected InvalidState on double-suspend"),
    }
}

/// Reinstating an already-active driver returns `InvalidState`.
#[test]
fn test_reinstate_active_driver_returns_invalid_state() {
    let (env, admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    let result = client.try_reinstate_driver(&admin, &driver);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::InvalidState.into()),
        _ => panic!("Expected InvalidState when reinstating an already-active driver"),
    }
}

/// Suspending a non-existent driver returns `ProviderNotFound`.
#[test]
fn test_suspend_nonexistent_driver_returns_provider_not_found() {
    let (env, admin, client, _, _) = setup();
    let ghost = Address::generate(&env);

    let result = client.try_suspend_driver(&admin, &ghost);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::ProviderNotFound.into()),
        _ => panic!("Expected ProviderNotFound for suspend on unregistered driver"),
    }
}

/// After reinstatement, reputation calls continue to work normally.
#[test]
fn test_reinstated_driver_reputation_resumes_normally() {
    let (env, admin, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.suspend_driver(&admin, &driver);
    client.reinstate_driver(&admin, &driver);

    // Should succeed without error.
    client.increase_reputation(&delivery_contract, &driver, &10u64, &1000u32, &false);
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 55);
    assert_eq!(profile.deliveries_completed, 1);
    assert_eq!(profile.status, shared_types::DriverStatus::Active);
}

// ── Suspension gating for reputation updates ────────────────────────────────
//
// Regression coverage: a suspended driver's profile is frozen for audit, so
// the reputation-minting entry points must reject updates with `InvalidState`
// until `reinstate_driver` restores normal scoring. Penalties are
// deliberately exempt — see `test_suspended_driver_still_receives_penalties`.

/// A suspended driver must not receive `increase_reputation` updates.
#[test]
fn test_suspended_driver_cannot_receive_reputation_increases() {
    let (env, admin, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    client.suspend_driver(&admin, &driver);

    let result =
        client.try_increase_reputation(&delivery_contract, &driver, &1u64, &1000u32, &false);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::InvalidState.into()),
        _ => panic!("Expected InvalidState for increase_reputation on a suspended driver"),
    }

    // Profile untouched: no points credited, no delivery counted.
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 50);
    assert_eq!(profile.deliveries_completed, 0);
}

/// A suspended driver must not receive flat `award_reputation` bonuses either.
#[test]
fn test_suspended_driver_cannot_receive_reputation_awards() {
    let (env, admin, client, _, dispute_contract) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    client.suspend_driver(&admin, &driver);

    let result = client.try_award_reputation(&dispute_contract, &driver, &10u32);
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::InvalidState.into()),
        _ => panic!("Expected InvalidState for award_reputation on a suspended driver"),
    }
    assert_eq!(client.get_driver_profile(&driver).reputation_score, 50);
}

/// Penalties are exempt from the suspension gate: a disciplinary decrease
/// (e.g. a dispute ruling against the driver) must still land while the
/// driver is suspended, otherwise suspension would shield wrongdoers from
/// punishment.
#[test]
fn test_suspended_driver_still_receives_penalties() {
    let (env, admin, client, _, dispute_contract) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    client.suspend_driver(&admin, &driver);

    client.decrease_reputation(&dispute_contract, &driver, &1u64, &10u32, &None);
    assert_eq!(client.get_driver_profile(&driver).reputation_score, 40);
}

/// Reinstatement restores normal scoring: the frozen profile resumes from its
/// preserved score and keeps counting deliveries.
#[test]
fn test_reinstatement_restores_normal_scoring() {
    let (env, admin, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    // Build history before suspension: 50 + 5 = 55.
    client.increase_reputation(&delivery_contract, &driver, &1u64, &1000u32, &false);
    client.suspend_driver(&admin, &driver);

    // Frozen while suspended: no points, no delivery counted.
    let frozen =
        client.try_increase_reputation(&delivery_contract, &driver, &2u64, &1000u32, &false);
    assert!(frozen.is_err(), "suspended driver must not gain reputation");
    assert_eq!(client.get_driver_profile(&driver).reputation_score, 55);
    assert_eq!(client.get_driver_profile(&driver).deliveries_completed, 1);

    // Reinstated scoring continues from the preserved score: 55 + 5 = 60.
    client.reinstate_driver(&admin, &driver);
    client.increase_reputation(&delivery_contract, &driver, &3u64, &1000u32, &false);
    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, 60);
    assert_eq!(profile.deliveries_completed, 2);
    assert_eq!(profile.status, shared_types::DriverStatus::Active);
}

/// Full suspend → reinstate → suspend cycle works correctly.
#[test]
fn test_suspend_reinstate_cycle() {
    let (env, admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.suspend_driver(&admin, &driver);
    assert_eq!(client.get_driver_profile(&driver).status, shared_types::DriverStatus::Suspended);

    client.reinstate_driver(&admin, &driver);
    assert_eq!(client.get_driver_profile(&driver).status, shared_types::DriverStatus::Active);

    client.suspend_driver(&admin, &driver);
    assert_eq!(client.get_driver_profile(&driver).status, shared_types::DriverStatus::Suspended);
}

/// Existing registration and reputation flows are unaffected for active drivers.
#[test]
fn test_existing_flows_unaffected_for_active_drivers() {
    let (env, admin, client, delivery_contract, dispute_contract) = setup_wired();
    let driver = Address::generate(&env);

    // Full existing flow still works end-to-end.
    client.register_driver(&driver);
    client.update_driver_kyc_status(&admin, &driver, &true);
    client.increase_reputation(&delivery_contract, &driver, &1u64, &6000u32, &true);
    client.decrease_reputation(&dispute_contract, &driver, &1u64, &3u32, &None);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.kyc_verified, true);
    assert_eq!(profile.deliveries_completed, 1);
    // 50 (start) + 10 (base 5 + heavy 3 + fragile 2) - 3 = 57
    assert_eq!(profile.reputation_score, 57);
    assert_eq!(profile.status, shared_types::DriverStatus::Active);
    assert!(!client.is_driver_suspended(&driver));
}

// ── Issue #437 — reputation arithmetic must not overflow ──────────────────────
//
// `increase_reputation` derives the per-delivery point total from the
// admin-configurable `ReputationConfig`. The accumulation used a raw `+=` on
// `u32`, which overflows (and panics, since the release profile enables
// `overflow-checks`) if the configured fields are large enough to wrap —
// permanently bricking reputation credit for every subsequent delivery. The
// total must be well-defined regardless of configuration, and the score must
// always land on the `MAX_REPUTATION` ceiling.

/// The largest point values `set_reputation_config` will accept (each field is
/// bounded by `MAX_REPUTATION`), combined for a heavy + fragile delivery. Even
/// at the configuration ceiling the call must succeed and clamp the score
/// rather than overflow the `u32` accumulation.
#[test]
fn test_increase_reputation_large_config_does_not_overflow() {
    let (env, admin, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    // Every field at the maximum the setter permits.
    client.set_reputation_config(
        &admin,
        &ReputationConfig {
            base_points: MAX_REPUTATION,
            heavy_cargo_points: MAX_REPUTATION,
            fragile_points: MAX_REPUTATION,
        },
    );

    // base + heavy + fragile: the exact accumulation that used to wrap.
    client.increase_reputation(&delivery_contract, &driver, &1u64, &10_000u32, &true);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, MAX_REPUTATION);
    assert_eq!(profile.deliveries_completed, 1);
}

/// Repeated maximum-size deliveries must keep crediting reputation rather than
/// panicking partway through, and must stay pinned at the ceiling.
#[test]
fn test_increase_reputation_repeated_maximum_deliveries_stay_bounded() {
    let (env, admin, client, delivery_contract, _) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.set_reputation_config(
        &admin,
        &ReputationConfig {
            base_points: MAX_REPUTATION,
            heavy_cargo_points: MAX_REPUTATION,
            fragile_points: MAX_REPUTATION,
        },
    );

    for i in 0..5u64 {
        client.increase_reputation(&delivery_contract, &driver, &i, &10_000u32, &true);
    }

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.reputation_score, MAX_REPUTATION);
    assert_eq!(profile.deliveries_completed, 5);
}

/// `award_reputation` now routes through the same `reputation_up` helper as
/// `increase_reputation`, so a huge flat award clamps instead of overflowing.
#[test]
fn test_award_reputation_huge_points_clamp_instead_of_overflowing() {
    let (env, _, client, _, dispute_contract) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    client.award_reputation(&dispute_contract, &driver, &u32::MAX);

    assert_eq!(
        client.get_driver_profile(&driver).reputation_score,
        MAX_REPUTATION
    );
}

/// Issue #586: reinstate_driver must validate Suspended→Active transition and
/// emit driver_reinstated event with admin and driver address.
#[test]
fn test_reinstate_driver_requires_suspended_status() {
    let (env, admin, client, _, _) = setup_wired();
    let driver = Address::generate(&env);

    // Register (status = Active), so reinstating should fail.
    client.register_driver(&driver);

    let err = client
        .try_reinstate_driver(&admin, &driver)
        .unwrap_err()
        .unwrap();
    assert_eq!(err, TrustchainError::InvalidState.into());
}

/// Issue #586: reinstate_driver succeeds when driver is Suspended.
#[test]
fn test_reinstate_driver_from_suspended() {
    let (env, admin, client, _, _) = setup_wired();
    let driver = Address::generate(&env);

    client.register_driver(&driver);
    client.suspend_driver(&admin, &driver);

    assert_eq!(
        client.get_driver_profile(&driver).status,
        shared_types::DriverStatus::Suspended
    );

    client.reinstate_driver(&admin, &driver);

    let profile = client.get_driver_profile(&driver);
    assert_eq!(profile.status, shared_types::DriverStatus::Active);
}

/// Issue #587: register_driver emits DriverRegisteredEvent with kyc_verified
/// and starting_score fields.
#[test]
fn test_register_driver_emits_event_with_kyc_and_score() {
    let (env, _, client, _, _) = setup_wired();
    let driver = Address::generate(&env);

    client.register_driver(&driver);

    // Verify driver_registered event was emitted.
    assert_last_topic(&env, "driver_registered");

    let profile = client.get_driver_profile(&driver);
    assert!(!profile.kyc_verified);
    assert_eq!(profile.reputation_score, INITIAL_REPUTATION_SCORE);
}

// ── Driver profile archival recovery ─────────────────────────────────────────

fn driver_profile_ttl(env: &Env, client: &IdentityReputationContractClient, driver: &Address) -> u32 {
    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::DriverProfile(driver.clone()))
    })
}

/// Advance far enough that the remaining TTL drops below the extension
/// threshold, so any `extend_ttl` call is observable.
fn age_past_ttl_threshold(env: &Env) {
    env.ledger().with_mut(|l| {
        l.sequence_number += ttl::LEDGER_TTL_EXTEND_TO - ttl::LEDGER_TTL_THRESHOLD + 1;
    });
}

#[test]
fn test_driver_profile_reads_do_not_extend_ttl() {
    let (env, _admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    age_past_ttl_threshold(&env);
    let before = driver_profile_ttl(&env, &client, &driver);

    assert!(client.has_driver_profile(&driver));
    client.get_driver_profile(&driver);
    assert!(!client.is_driver_suspended(&driver));

    assert_eq!(driver_profile_ttl(&env, &client, &driver), before);
}

#[test]
fn test_register_driver_for_returning_driver_extends_ttl_and_keeps_history() {
    let (env, admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    client.update_driver_kyc_status(&admin, &driver, &true);
    client.suspend_driver(&admin, &driver);
    age_past_ttl_threshold(&env);
    assert!(driver_profile_ttl(&env, &client, &driver) < ttl::LEDGER_TTL_THRESHOLD);

    let profile = client.register_driver(&driver);

    assert_eq!(driver_profile_ttl(&env, &client, &driver), ttl::LEDGER_TTL_EXTEND_TO);
    // Re-registration must still not reset history or lift the suspension.
    assert!(profile.kyc_verified);
    assert_eq!(profile.status, DriverStatus::Suspended);
    assert_eq!(client.get_driver_profile(&driver), profile);
}

#[test]
fn test_extend_driver_profile_ttl_refreshes_existing_profile() {
    let (env, _admin, client, _, _) = setup();
    let driver = Address::generate(&env);
    let registered = client.register_driver(&driver);
    age_past_ttl_threshold(&env);

    let profile = client.extend_driver_profile_ttl(&driver);

    assert_eq!(profile, registered);
    assert_eq!(driver_profile_ttl(&env, &client, &driver), ttl::LEDGER_TTL_EXTEND_TO);
}

#[test]
fn test_extend_driver_profile_ttl_needs_no_authorization() {
    let env = Env::default();
    let contract_id = env.register(IdentityReputationContract, ());
    let client = IdentityReputationContractClient::new(&env, &contract_id);
    let driver = Address::generate(&env);
    env.mock_all_auths();
    client.register_driver(&driver);
    env.set_auths(&[]);

    client.extend_driver_profile_ttl(&driver);
    assert!(env.auths().is_empty());
}

#[test]
fn test_extend_driver_profile_ttl_rejects_unregistered_driver() {
    let (env, _admin, client, _, _) = setup();
    let result = client.try_extend_driver_profile_ttl(&Address::generate(&env));
    match result {
        Err(Ok(err)) => assert_eq!(err, TrustchainError::ProviderNotFound.into()),
        _ => panic!("Expected TrustchainError::ProviderNotFound"),
    }
}


#[test]
fn test_set_and_confirm_escrow_contract_direct_pause_check() {
    let env = Env::default();
    env.mock_all_auths_allowing_non_root_auth();

    let escrow_id = env.register(escrow_contract::EscrowContract, ());
    let delivery_id = env.register(delivery_contract::DeliveryContract, ());
    let identity_id = env.register(IdentityReputationContract, ());
    let admin = Address::generate(&env);
    let token_admin = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(token_admin)
        .address();

    let escrow_client = escrow_contract::EscrowContractClient::new(&env, &escrow_id);
    escrow_client.init(&admin, &token, &0);
    delivery_contract::DeliveryContractClient::new(&env, &delivery_id).init(&admin, &escrow_id);

    let client = IdentityReputationContractClient::new(&env, &identity_id);
    let dispute_contract = Address::generate(&env);
    client.init(&admin, &delivery_id, &dispute_contract);

    // Propose + confirm escrow contract (timelocked).
    client.set_escrow_contract(&admin, &escrow_id);
    let pending = client.get_pending_escrow_contract().unwrap();
    assert_eq!(pending.address, escrow_id);
    env.ledger().with_mut(|li| {
        li.timestamp = pending.activates_at;
    });
    client.confirm_escrow_contract();
    assert_eq!(client.get_escrow_contract(), Some(escrow_id.clone()));

    // Pause escrow; reputation writes must fail via direct escrow check.
    escrow_client.set_paused(&admin, &true);
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    let err = client
        .try_award_reputation(&dispute_contract, &driver, &5u32)
        .unwrap_err()
        .unwrap();
    assert_eq!(err, TrustchainError::ProtocolPaused.into());
}

#[test]
fn test_pause_check_falls_back_to_delivery_when_escrow_not_wired() {
    let env = Env::default();
    env.mock_all_auths_allowing_non_root_auth();

    let escrow_id = env.register(escrow_contract::EscrowContract, ());
    let delivery_id = env.register(delivery_contract::DeliveryContract, ());
    let identity_id = env.register(IdentityReputationContract, ());
    let admin = Address::generate(&env);
    let token_admin = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(token_admin)
        .address();

    let escrow_client = escrow_contract::EscrowContractClient::new(&env, &escrow_id);
    escrow_client.init(&admin, &token, &0);
    delivery_contract::DeliveryContractClient::new(&env, &delivery_id).init(&admin, &escrow_id);

    let client = IdentityReputationContractClient::new(&env, &identity_id);
    let dispute_contract = Address::generate(&env);
    client.init(&admin, &delivery_id, &dispute_contract);

    // No escrow contract wired on identity; fallback uses delivery->escrow.
    assert_eq!(client.get_escrow_contract(), None);
    escrow_client.set_paused(&admin, &true);
    let driver = Address::generate(&env);
    client.register_driver(&driver);
    let err = client
        .try_increase_reputation(&dispute_contract, &driver, &1u64, &1000u32, &false)
        .unwrap_err()
        .unwrap();
    assert_eq!(err, TrustchainError::ProtocolPaused.into());
}

#[test]
fn test_increase_reputation_saturates_deliveries_completed_at_u32_max() {
    let (env, admin, client, delivery_contract, _dispute) = setup_wired();
    let driver = Address::generate(&env);
    client.register_driver(&driver);

    // Force the counter to the boundary directly in storage.
    let key = DataKey::DriverProfile(driver.clone());
    env.as_contract(&client.address, || {
        let mut profile: DriverProfile = env
            .storage()
            .persistent()
            .get(&key)
            .expect("profile must exist");
        profile.deliveries_completed = u32::MAX;
        env.storage().persistent().set(&key, &profile);
    });

    let before = client.get_driver_profile(&driver);
    assert_eq!(before.deliveries_completed, u32::MAX);

    client.increase_reputation(&delivery_contract, &driver, &99u64, &1000u32, &false);

    let after = client.get_driver_profile(&driver);
    assert_eq!(after.deliveries_completed, u32::MAX);
    assert!(after.reputation_score >= before.reputation_score);

    // Confirm cap event was emitted.
    let events = env.events().all();
    let mut saw_cap = false;
    for raw in events.events().iter() {
        let xdr::ContractEventBody::V0(body) = raw.body;
        let mut topics = soroban_sdk::Vec::new(&env);
        for topic in body.topics.iter() {
            topics.push_back(Val::try_from_val(&env, topic).expect("decode topic"));
        }
        let topic0: Symbol = Symbol::try_from_val(&env, &topics.get(0).unwrap()).unwrap();
        if topic0 == Symbol::new(&env, "driver_deliveries_capped") {
            saw_cap = true;
            break;
        }
    }
    assert!(saw_cap, "driver_deliveries_capped event not found");
}
