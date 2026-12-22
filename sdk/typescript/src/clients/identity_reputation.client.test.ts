import { describe, expect, it } from 'vitest';
import { decodeDriverStatus } from './identity_reputation.client';
import { DriverStatus } from '../types/common.types';
import fs from 'fs';
import path from 'path';

const CLIENT_PATH = path.resolve(__dirname, './identity_reputation.client.ts');
const TYPES_PATH = path.resolve(__dirname, '../types/identity_reputation.types.ts');

describe('decodeDriverStatus', () => {
  it('decodes known Active status', () => {
    expect(decodeDriverStatus('Active')).toBe(DriverStatus.Active);
  });

  it('decodes known Suspended status', () => {
    expect(decodeDriverStatus('Suspended')).toBe(DriverStatus.Suspended);
  });

  it('rejects null', () => {
    expect(() => decodeDriverStatus(null)).toThrow();
  });

  it('rejects unknown status values', () => {
    expect(() => decodeDriverStatus('Unknown')).toThrow();
    expect(() => decodeDriverStatus('active')).toThrow();
    expect(() => decodeDriverStatus('')).toThrow();
    expect(() => decodeDriverStatus(undefined)).toThrow();
  });
});

// Issue #225 — the SDK must serialize decrease_reputation arguments in the
// same order and types the contract expects:
//   caller: Address, driver: Address, delivery_id: u64, points: u32, reason: u32
describe('decreaseReputation serialization (Issue #225)', () => {
  const client = fs.readFileSync(CLIENT_PATH, 'utf8');
  const types = fs.readFileSync(TYPES_PATH, 'utf8');

  it('DecreaseReputationParams includes deliveryId and reason fields', () => {
    expect(types).toContain('deliveryId: bigint');
    expect(types).toContain('reason: number');
  });

  it('dispatches all five arguments to the contract in contract order', () => {
    // Verifies the exact call site: caller, driver, u64(deliveryId), u32(points), u32(reason)
    expect(client).toContain(
      "'decrease_reputation',\n      [address(params.caller), address(params.driver), u64(params.deliveryId), u32(params.points), u32(params.reason)],"
    );
  });

  it('points and reason are serialized as distinct u32 slots', () => {
    // Both must use u32(), not u64(), so they occupy separate 4-byte slots
    expect(client).toContain('u32(params.points)');
    expect(client).toContain('u32(params.reason)');
  });

  it('deliveryId uses u64 to survive large values unchanged', () => {
    // A large u64 delivery ID must not be truncated to u32
    expect(client).toContain('u64(params.deliveryId)');
  });
});
