import { ContractInvoker } from './invoker';

describe('ContractInvoker server option resolution', () => {
  test('uses canonical serverUrl', () => {
    const invoker = new ContractInvoker('C'.padEnd(56, 'A'), {
      serverUrl: 'https://soroban-testnet.stellar.org',
      networkPassphrase: 'Test SDF Network ; September 2015',
      sourceAccount: 'G'.padEnd(56, 'A'),
    });

    const server = (invoker as any).server((invoker as any).defaults);
    expect((server as any).serverURL.toString()).toBe('https://soroban-testnet.stellar.org/');
  });

  test('accepts rpcUrl as a backward-compatible alias', () => {
    const invoker = new ContractInvoker('C'.padEnd(56, 'A'), {
      rpcUrl: 'http://localhost:8000',
      networkPassphrase: 'Test SDF Network ; September 2015',
      sourceAccount: 'G'.padEnd(56, 'A'),
    } as any);

    const server = (invoker as any).server((invoker as any).defaults);
    expect((server as any).serverURL.toString()).toBe('http://localhost:8000/');
  });

  test('prefers serverUrl over rpcUrl when both are provided', () => {
    const invoker = new ContractInvoker('C'.padEnd(56, 'A'), {
      serverUrl: 'https://preferred.example',
      rpcUrl: 'https://alias.example',
      networkPassphrase: 'Test SDF Network ; September 2015',
      sourceAccount: 'G'.padEnd(56, 'A'),
    } as any);

    const server = (invoker as any).server((invoker as any).defaults);
    expect((server as any).serverURL.toString()).toBe('https://preferred.example/');
  });

  test('throws the canonical missing-option name when no URL is configured', () => {
    const invoker = new ContractInvoker('C'.padEnd(56, 'A'), {
      networkPassphrase: 'Test SDF Network ; September 2015',
      sourceAccount: 'G'.padEnd(56, 'A'),
    });

    expect(() => (invoker as any).server((invoker as any).defaults)).toThrow(
      'Missing required option: serverUrl'
    );
  });
});
