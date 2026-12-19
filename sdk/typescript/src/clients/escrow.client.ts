/**
 * Typed SDK client for EscrowContract
 */

import * EscrowTypes from '../types/escrow.types';
import { nativeToScVal } from '@stellar/stellar-sdk';
import { EscrowRecord, ContractInvokeOptions } from '../types/common.types';
import { ContractInvoker, address, bool, i128, map, u32, u64, vec } from './invoker';

export class EscrowClient {
  private readonly invoker: ContractInvoker;

  constructor(contractId: string, options: ContractInvokeOptions = {}) {
    this.invoker = new ContractInvoker(contractId, options);
  }

  /**
   * Initialize the escrow contract with admin and platform fee configuration
   */
  async init(params: EscrowTypes.InitParams, options?: ContractInvokeOptions): Promise<void> {
    await this.invoker.call('init', [address(params.admin), address(params.token), u32(params.platformFeeBps)], options);
  }

  /**
   * Update the platform fee percentage
   */
  async updatePlatformFee(
    params: EscrowTypes.UpdatePlatformFeeParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('update_platform_fee', [address(params.admin), u32(params.newFeeBps)], options);
  }

  /**
   * Get the current platform fee in basis points
   */
  async getPlatformFee(options?: ContractInvokeOptions): Promise<number> {
    return Number(await this.invoker.call('get_platform_fee', [], options));
  }

  /**
   * Get the admin address
   */
  async getAdmin(options?: ContractInvokeOptions): Promise<string> {
    return String(await this.invoker.call('get_admin', [], options));
  }

  /**
   * Get the token address used by this contract
   */
  async getToken(options?: ContractInvokeOptions): Promise<string> {
    return String(await this.invoker.call('get_token', [], options));
  }

  /**
   * Set volume thresholds and fee discounts for high-volume senders (admin only)
   */
  async setVolumeTiers(
    params: EscrowTypes.SetVolumeTiersParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    const tiers = vec(params.tiers.map((tier) =>
      map([
        ['volume_threshold', u32(tier.volumeThreshold)],
        ['discount_bps', u32(tier.discountBps)],
      ])
    ));
    await this.invoker.call('set_volume_tiers', [address(params.admin), tiers], options);
  }

  /**
   * Get configured sender volume thresholds and discounts
   */
  async getVolumeTiers(options?: ContractInvokeOptions): Promise<EscrowTypes.VolumeTier[]> {
    const result = await this.invoker.call('get_volume_tiers', [], options);
    return (result as Array<Record<string, unknown>>).map((tier) => ({
      volumeThreshold: Number(tier.volume_threshold),
      discountBps: Number(tier.discount_bps),
    }));
  }

  /**
   * Get a sender's accumulated volume
   */
  async getSenderVolume(sender: string, options?: ContractInvokeOptions): Promise<number> {
    return Number(await this.invoker.call('get_sender_volume', [address(sender)], options));
  }

  /**
   * Create a new escrow for a delivery.
   *
   * The on-chain `create_escrow` returns unit, so this method resolves to
   * `void`. The caller supplies `deliveryId` in `params`; that value is the
   * escrow identifier used by subsequent operations (release, refund, etc.).
   */
  async createEscrow(params: EscrowTypes.CreateEscrowParams, options?: ContractInvokeOptions): Promise<void> {
    await this.invoker.call('create_escrow', [address(params.sender), address(params.recipient), address(params.driver), u64(params.deliveryId), address(params.token), i128(params.amount), params.fleetId === undefined ? xdrVoid() : u64(params.fleetId)], options);
  }

  /**
   * Create multiple escrows in a single transaction.
   *
   * Contract signature: `create_escrows_batch(sender, recipient, token, escrow_list)`.
   * The batch call must pass exactly these four arguments — no per-batch fleetId.
   *
   * The on-chain `create_escrows_batch` returns a `u32` count of the escrows
   * created, so this method resolves to that count (`number`), not a list of
   * escrow IDs.
   */
  async createEscrowsBatch(
    params: EscrowTypes.CreateEscrowBatchParams,
    options?: ContractInvokeOptions
  ): Promise<number> {
    // `create_escrows_batch` takes a `Vec<(u64, Address, i128, Option<u64>)>`,
    // so each entry must be encoded as its own Vec ScVal, not a bare array.
    const entries = params.escrowList.map((entry) =>
      vec([
        u64(entry.deliveryId),
        address(entry.driver),
        i128(entry.amount),
        entry.fleetId === undefined ? xdrVoid() : u64(entry.fleetId),
      ])
    );
    const result = await this.invoker.call('create_escrows_batch', [address(params.sender), address(params.recipient), address(params.token), vec(entries)], options);
    return Number(result);
  }

  /**
   * Release funds to driver for a completed delivery
   */
  async releaseEscrow(
    params: EscrowTypes.ReleaseEscrowParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('release_escrow', [address(params.caller), u64(params.deliveryId)], options);
  }

  /**
   * Refund escrowed funds to sender
   */
  async refundEscrow(
    params: EscrowTypes.RefundEscrowParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('refund_escrow', [address(params.caller), u64(params.deliveryId)], options);
  }

  /**
   * Raise a dispute on an escrow
   */
  async raiseDispute(
    params: EscrowTypes.RaiseDisputeParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('raise_dispute', [address(params.caller), u64(params.deliveryId)], options);
  }

  /**
   * Resolve a dispute by releasing to driver or refunding sender
   */
  async resolveDispute(
    params: EscrowTypes.ResolveDisputeParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('resolve_dispute', [address(params.caller), u64(params.deliveryId), bool(params.releaseToDriver)], options);
  }

  /**
   * Resolve a dispute by splitting funds between sender and driver
   */
  async resolveDisputeSplit(
    params: EscrowTypes.ResolveDisputeSplitParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('resolve_dispute_split', [address(params.caller), u64(params.deliveryId), u32(params.senderShareBps)], options);
  }

  /**
   * Release escrow funds that are on holdback
   */
  async releaseHoldbackEscrow(
    params: EscrowTypes.ReleaseHoldbackEscrowParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('release_holdback_escrow', [address(params.caller), u64(params.deliveryId)], options);
  }

  /**
   * Permissionless counterpart to `releaseHoldbackEscrow`: settle an escrow
   * that has been in `Holdback` for at least the configured holdback window.
   *
   * This is the driver-protection fallback introduced in Issue #192 — without
   * it a recipient who never calls `releaseHoldbackEscrow` could strand the
   * driver's funds in `Holdback` indefinitely.
   */
  async releaseExpiredHoldback(
    params: EscrowTypes.ReleaseExpiredHoldbackParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('release_expired_holdback', [u64(params.deliveryId)], options);
  }

  /**
   * Mark an escrow as holdback
   */
  async markHoldbackEscrow(
    params: EscrowTypes.MarkHoldbackEscrowParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('mark_holdback_escrow', [address(params.caller), u64(params.deliveryId)], options);
  }

  /**
   * Read the on-chain protocol version (independent of the crate/SDK version).
   * See `SUPPORTED_PROTOCOL_VERSION` for the version this SDK targets.
   */
  async getProtocolVersion(options?: ContractInvokeOptions): Promise<number> {
    return Number(await this.invoker.call('get_protocol_version', [], options));
  }

  /**
   * Read the protocol slippage tolerance in basis points.
   */
  async getSlippageTolerance(options?: ContractInvokeOptions): Promise<number> {
    return Number(await this.invoker.call('get_slippage_tolerance', [], options));
  }

  /**
   * Update the protocol slippage tolerance in basis points (admin only).
   *
   * Values outside [0, MAX_SLIPPAGE_TOLERANCE_BPS] or non-integers throw a
   * `RangeError` locally; the contract reverts with `InvalidSlippageTolerance`
   * for the same inputs and with `Unauthorized` for a non-admin caller.
   */
  async updateSlippageTolerance(
    params: EscrowTypes.UpdateSlippageToleranceParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    const bps = params.newSlippageBps;
    if (!Number.isInteger(bps) || bps < 0 || bps > EscrowTypes.MAX_SLIPPAGE_TOLERANCE_BPS) {
      throw new RangeError(
        `slippage tolerance must be an integer within [0, ${EscrowTypes.MAX_SLIPPAGE_TOLERANCE_BPS}] bps, got ${bps}`
      );
    }
    await this.invoker.call('update_slippage_tolerance', [address(params.admin), u32(bps)], options);
  }

  /**
   * Set the holdback release delay in seconds (admin only).
   *
   * Out-of-range or non-integer values throw a `RangeError` locally; the
   * contract enforces the same inclusive bounds and reverts with
   * `InvalidState`. Reverts with `Unauthorized` for a non-admin caller.
   */
  async setHoldbackWindow(
    params: EscrowTypes.SetHoldbackWindowParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    const windowSeconds = assertHoldbackWindow(params.windowSeconds);
    await this.invoker.call('set_holdback_window', [address(params.admin), u64(windowSeconds)], options);
  }

  /**
   * Read the holdback window currently applied, in seconds. Returns
   * `DEFAULT_HOLDBACK_WINDOW_SECONDS` when the admin has never set one.
   */
  async getHoldbackWindow(options?: ContractInvokeOptions): Promise<bigint> {
    return BigInt(String(await this.invoker.call('get_holdback_window', [], options)));
  }

  /**
   * Get an escrow record by delivery ID
   */
  async getEscrow(deliveryId: bigint, options?: ContractInvokeOptions): Promise<EscrowRecord> {
    return decodeEscrow(await this.invoker.call('get_escrow', [u64(deliveryId)], options));
  }

  /**
   * Get all escrow IDs for a sender
   */
  async getEscrowsBySender(sender: string, options?: ContractInvokeOptions): Promise<bigint[]> {
    return decodeIds(await this.invoker.call('get_escrows_by_sender', [address(sender)], options));
  }

  /**
   * Get all escrow IDs for a recipient
   */
  async getEscrowsByRecipient(recipient: string, options?: ContractInvokeOptions): Promise<bigint[]> {
    return decodeIds(await this.invoker.call('get_escrows_by_recipient', [address(recipient)], options));
  }

  /**
   * Get all escrow IDs for a driver
   */
  async getEscrowsByDriver(driver: string, options?: ContractInvokeOptions): Promise<bigint[]> {
    return decodeIds(await this.invoker.call('get_escrows_by_driver', [address(driver)], options));
  }

  /**
   * Get a page of escrow IDs for `owner`, filtered by role.
   *
   * `kind` matches `contracts/escrow_contract/lib.rs::get_escrows_page`'s
   * discriminant: 0 = sender, 1 = recipient, 2 = driver.
   */
  async getEscrowsPage(
    owner: string,
    kind: EscrowTypes.EscrowPartyKind,
    offset: number,
    limit: number,
    options?: ContractInvokeOptions
  ): Promise<bigint[]> {
    return decodeIds(
      await this.invoker.call(
        'get_escrows_page',
        [address(owner), u32(kind), u32(offset), u32(limit)],
        options
      )
    );
  }

  /**
   * Get the total amount of `token` currently locked across all escrows.
   *
   * This is the protocol's solvency metric: it should always be backed by an
   * equal or greater token balance held by the contract.
   */
  async getTotalLocked(token: string, options?: ContractInvokeOptions): Promise<bigint> {
    return BigInt(String(await this.invoker.call('get_total_locked', [address(token)], options)));
  }

  /**
   * Get the amount of `token` held by the contract that is not tracked by any
   * escrow record, without executing a sweep.
   *
   * Untracked balance = contract balance − total locked. Returns `0` when
   * there is nothing to sweep. Use this to verify the amount before calling
   * {@link EscrowClient.sweepUntrackedBalance} and to monitor the contract's
   * solvency.
   */
  async getUntrackedBalance(token: string, options?: ContractInvokeOptions): Promise<bigint> {
    return BigInt(String(await this.invoker.call('get_untracked_balance', [address(token)], options)));
  }

  /**
   * Sweep the untracked `token` balance to a treasury wallet. Admin only.
   *
   * Returns the amount swept; `0` when the contract holds nothing beyond its
   * tracked escrows. The sweep is a no-op while the protocol is paused.
   */
  async sweepUntrackedBalance(
    params: EscrowTypes.SweepParams,
    options?: ContractInvokeOptions
  ): Promise<bigint> {
    const result = await this.invoker.call(
      'sweep_untracked_balance',
      [address(params.admin), address(params.token), address(params.recipient)],
      options
    );
    return BigInt(String(result));
  }

  /**
   * Freeze an escrow's funds on behalf of the dispute resolution contract.
   *
   * Role check: `params.caller` must be the configured
   * `dispute_resolution_contract` (`Unauthorized` otherwise; `NotInitialized`
   * if none is configured). Incident responders should use
   * {@link EscrowClient.adminFreezeFunds} instead.
   *
   * Moves a `Locked` or `Holdback` escrow to `Paused`; never transfers funds.
   * Already-`Paused` escrows are a no-op, terminal escrows (`Released`,
   * `Refunded`, `Split`) reject with `InvalidState`. Works while the protocol
   * is paused.
   */
  async freezeFunds(params: EscrowTypes.FreezeFundsParams, options?: ContractInvokeOptions): Promise<void> {
    await this.invoker.call('freeze_funds', [address(params.caller), u64(params.deliveryId)], options);
  }

  /**
   * Emergency freeze of an escrow by the protocol admin.
   *
   * Role check: `params.admin` must sign and match the stored admin
   * (`Unauthorized` otherwise). Same state rules as
   * {@link EscrowClient.freezeFunds}, is not blocked by a protocol pause, and
   * also syncs the delivery record to `Disputed` when a delivery contract is
   * configured.
   *
   * Recovery: a frozen escrow is settled through the dispute path —
   * {@link EscrowClient.resolveDispute} or
   * {@link EscrowClient.resolveDisputeSplit}.
   */
  async adminFreezeFunds(
    params: EscrowTypes.AdminFreezeFundsParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('admin_freeze_funds', [address(params.admin), u64(params.deliveryId)], options);
  }

  /**
   * Reclaim an escrow that has expired
   */
  async reclaimExpiredEscrow(
    params: EscrowTypes.ReclaimExpiredEscrowParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('reclaim_expired_escrow', [u64(params.deliveryId)], options);
  }

  /**
   * Get the settlement contract address
   */
  async getSettlementContract(options?: ContractInvokeOptions): Promise<string | null> {
    return decodeOptionalAddress(await this.invoker.call('get_settlement_contract', [], options));
  }

  /**
   * Get the pending settlement contract change, if any timelock proposal is in-flight.
   * Returns null when no change is pending.
   */
  async getPendingSettlementContract(options?: ContractInvokeOptions): Promise<EscrowTypes.PendingSettlementContractInfo | null> {
    const raw = await this.invoker.call('get_pending_settlement_contract', [], options);
    if (raw === null || raw === undefined) return null;
    const record = raw as Record<string, unknown>;
    return {
      settlementContract: String(record.settlement_contract),
      activatesAt: BigInt(String(record.activates_at)),
    };
  }

  /**
   * Set the settlement contract address (proposes a timelocked change)
   */
  async setSettlementContract(
    params: EscrowTypes.SetSettlementContractParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('set_settlement_contract', [address(params.admin), address(params.settlementContract)], options);
  }

  /**
   * Confirm a previously proposed settlement contract change once its timelock has elapsed.
   */
  async confirmSettlementContract(
    params: EscrowTypes.ConfirmSettlementContractParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('confirm_settlement_contract', [address(params.admin)], options);
  }

  /**
   * Get the active delivery peer contract address. `null` means delivery
   * verification is disabled.
   */
  async getDeliveryContract(options?: ContractInvokeOptions): Promise<string | null> {
    return decodeOptionalAddress(await this.invoker.call('get_delivery_contract', [], options));
  }

  /**
   * Get the in-flight delivery contract rotation, or `null` when none is pending.
   */
  async getPendingDeliveryContract(
    options?: ContractInvokeOptions
  ): Promise<EscrowTypes.PendingDeliveryContractInfo | null> {
    const raw = await this.invoker.call('get_pending_delivery_contract', [], options);
    if (raw === null || raw === undefined) return null;
    const record = raw as Record<string, unknown>;
    return {
      deliveryContract: String(record.address),
      proposedBy: String(record.proposed_by),
      activatesAt: BigInt(String(record.activates_at)),
    };
  }

  /**
   * Propose rotating the delivery peer contract (admin only).
   *
   * The change does not take effect immediately: it is stored as pending and
   * only becomes active after the peer-contract timelock elapses and
   * {@link EscrowClient.confirmDeliveryContract} is called. A new proposal
   * replaces any existing pending one and restarts the timelock.
   */
  async proposeDeliveryContract(
    params: EscrowTypes.ProposeDeliveryContractParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('set_delivery_contract', [address(params.admin), address(params.deliveryContract)], options);
  }

  /**
   * Activate the pending delivery contract rotation.
   *
   * Permissionless once the timelock has elapsed. The contract rejects the call
   * with `NoPendingContractChange` when nothing is pending, and with
   * `ContractChangeTimelockNotElapsed` before `activatesAt`; in both cases the
   * active delivery contract is left unchanged.
   */
  async confirmDeliveryContract(options?: ContractInvokeOptions): Promise<void> {
    await this.invoker.call('confirm_delivery_contract', [], options);
  }

  /**
   * Get the fleet management contract address
   */
  async getFleetManagementContract(options?: ContractInvokeOptions): Promise<string | null> {
    return decodeOptionalAddress(await this.invoker.call('get_fleet_management_contract', [], options));
  }

  /**
   * Set the fleet management contract address
   */
  async setFleetManagementContract(
    params: EscrowTypes.SetFleetManagementContractParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('set_fleet_management_contract', [address(params.admin), address(params.fleetContract)], options);
  }

  /**
   * Nominate a new admin (step 1 of the two-party handover).
   *
   * Requires `currentAdmin` to sign and to match the stored admin, otherwise
   * the contract rejects with `Unauthorized`. The stored admin is NOT changed
   * until the nominee calls {@link EscrowClient.acceptAdmin}; a new proposal
   * replaces any existing one.
   */
  async proposeAdmin(params: EscrowTypes.ProposeEscrowAdminParams, options?: ContractInvokeOptions): Promise<void> {
    await this.invoker.call('propose_admin', [address(params.currentAdmin), address(params.newAdmin)], options);
  }

  /**
   * Withdraw a pending admin nomination. Current admin only.
   *
   * Rejects with `InvalidState` when no proposal is pending and with
   * `Unauthorized` when `currentAdmin` is not the stored admin.
   */
  async cancelAdminProposal(
    params: EscrowTypes.CancelEscrowAdminProposalParams,
    options?: ContractInvokeOptions
  ): Promise<void> {
    await this.invoker.call('cancel_admin_proposal', [address(params.currentAdmin)], options);
  }

  /**
   * Accept a pending admin nomination (step 2 of the two-party handover).
   *
   * Requires `newAdmin` to sign and to equal the pending nominee, otherwise
   * the contract rejects with `Unauthorized` (`InvalidState` when nothing is
   * pending). On success the stored admin is replaced and the proposal cleared.
   */
  async acceptAdmin(params: EscrowTypes.AcceptEscrowAdminParams, options?: ContractInvokeOptions): Promise<void> {
    await this.invoker.call('accept_admin', [address(params.newAdmin)], options);
  }

  /**
   * Check if the protocol is paused
   */
  async isPaused(options?: ContractInvokeOptions): Promise<boolean> {
    return Boolean(await this.invoker.call('is_paused', [], options));
  }

  /**
   * Pause or unpause the protocol
   */
  async setPaused(admin: string, paused: boolean, options?: ContractInvokeOptions): Promise<void> {
    await this.invoker.call('set_paused', [address(admin), bool(paused)], options);
  }
}

function assertHoldbackWindow(value: bigint | number): bigint {
  if (typeof value === 'number' && !Number.isInteger(value)) {
    throw new RangeError(`holdback window must be an integer number of seconds, got ${value}`);
  }
  const seconds = BigInt(value);
  if (
    seconds < EscrowTypes.MIN_HOLDBACK_WINDOW_SECONDS ||
    seconds > EscrowTypes.MAX_HOLDBACK_WINDOW_SECONDS
  ) {
    throw new RangeError(
      `holdback window must be within [${EscrowTypes.MIN_HOLDBACK_WINDOW_SECONDS}, ${EscrowTypes.MAX_HOLDBACK_WINDOW_SECONDS}] seconds, got ${seconds}`
    );
  }
  return seconds;
}

function xdrVoid() {
  return nativeToScVal(null);
}

function decodeIds(value: unknown): bigint[] {
  return (value as unknown[]).map((id) => BigInt(String(id)));
}

function decodeOptionalAddress(value: unknown): string | null {
  return value === null || value === undefined ? null : String(value);
}

function readField(record: Record<string, unknown>, snake: string, camel: string): unknown {
  if (snake in record) return record[snake];
  if (camel in record) return record[camel];
  return undefined;
}

function decodeOptionalNumber(value: unknown): number | undefined {
  if (value === null || value === undefined) return undefined;
  return Number(value);
}

function decodeOptionalBigInt(value: unknown): bigint | undefined {
  if (value === null || value === undefined) return undefined;
  return BigInt(String(value));
}

function decodeOptionalString(value: unknown): string | undefined {
  if (value === null || value === undefined) return undefined;
  return String(value);
}

function decodeEscrow(raw: unknown): EscrowRecord {
  const record = (raw ?? {}) as Record<string, unknown>;
  const holdbackDeadlineRaw = readField(record, 'holdback_deadline', 'holdbackDeadline');
  const holdbackDeadline =
    holdbackDeadlineRaw === null || holdbackDeadlineRaw === undefined
      ? undefined
      : typeof holdbackDeadlineRaw === 'bigint'
        ? holdbackDeadlineRaw
        : Number(holdbackDeadlineRaw);

  return {
    deliveryId: BigInt(String(readField(record, 'delivery_id', 'deliveryId'))),
    sender: String(readField(record, 'sender', 'sender')),
    recipient: String(readField(record, 'recipient', 'recipient')),
    driver: String(readField(record, 'driver', 'driver')),
    token: String(readField(record, 'token', 'token')),
    amount: BigInt(String(readField(record, 'amount', 'amount'))),
    status: readField(record, 'status', 'status') as EscrowRecord['status'],
    createdAt: Number(readField(record, 'created_at', 'createdAt')),
    expiresAt: decodeOptionalNumber(readField(record, 'expires_at', 'expiresAt')),
    disputedBy: decodeOptionalString(readField(record, 'disputed_by', 'disputedBy')),
    disputedAt: decodeOptionalNumber(readField(record, 'disputed_at', 'disputedAt')),
    fleetId: decodeOptionalBigInt(readField(record, 'fleet_id', 'fleetId')),
    holdbackStartedAt: decodeOptionalNumber(readField(record, 'holdback_started_at', 'holdbackStartedAt')),
    holdbackDeadline,
    lockedFeeBps: Number(readField(record, 'locked_fee_bps', 'lockedFeeBps') ?? 0),
  };
}
