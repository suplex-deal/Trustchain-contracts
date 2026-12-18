#!/usr/bin/env bash
set -euo pipefail

# Deterministic contract tests for deployment and initialization scripts
# using stubbed `stellar` and `cargo` CLIs (no live network calls).

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

# Check jq is available
if ! command -v jq >/dev/null 2>&1; then
    echo "❌ jq is required to run deployment script tests." >&2
    exit 1
fi

# Set up isolated workspace copy
mkdir -p "$TMP_DIR/scripts" "$TMP_DIR/bin" "$TMP_DIR/target/wasm32v1-none/release"
cp "$REPO_ROOT/scripts/deploy-all-contracts.sh" "$TMP_DIR/scripts/"
cp "$REPO_ROOT/scripts/initialize-all-contracts.sh" "$TMP_DIR/scripts/"
chmod +x "$TMP_DIR/scripts/deploy-all-contracts.sh" "$TMP_DIR/scripts/initialize-all-contracts.sh"

CONTRACTS=(
    "escrow_contract"
    "delivery_contract"
    "dispute_resolution_contract"
    "fleet_management_contract"
    "identity_reputation_contract"
    "settlement_contract"
)

for c in "${CONTRACTS[@]}"; do
    printf 'stub-wasm-%s' "$c" > "$TMP_DIR/target/wasm32v1-none/release/${c}.wasm"
done

# Create stub cargo CLI
cat > "$TMP_DIR/bin/cargo" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$TMP_DIR/bin/cargo"

# Create stub stellar CLI
INVOKE_LOG="$TMP_DIR/stellar-invokes.log"
cat > "$TMP_DIR/bin/stellar" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

cmd="${1:-}"
sub="${2:-}"

if [ "$cmd" = "keys" ] && [ "$sub" = "address" ]; then
    echo "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"
    exit 0
fi

if [ "$cmd" = "contract" ] && [ "$sub" = "deploy" ]; then
    wasm_path=""
    while [ "$#" -gt 0 ]; do
        if [ "$1" = "--wasm" ]; then
            wasm_path="${2:-}"
            shift 2
        else
            shift
        fi
    done
    case "$(basename "$wasm_path")" in
        escrow_contract.wasm)              echo "CESCROWAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA01" ;;
        delivery_contract.wasm)            echo "CDELIVERYAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA02" ;;
        dispute_resolution_contract.wasm)  echo "CDISPUTEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA03" ;;
        fleet_management_contract.wasm)    echo "CFLEETAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA04" ;;
        identity_reputation_contract.wasm) echo "CIDENTITYAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA05" ;;
        settlement_contract.wasm)          echo "CSETTLEMENTAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA06" ;;
        *)
            echo "Unknown wasm: $wasm_path" >&2
            exit 1
            ;;
    esac
    exit 0
fi

if [ "$cmd" = "contract" ] && [ "$sub" = "invoke" ]; then
    echo "$*" >> "${STELLAR_INVOKE_LOG:-/dev/null}"
    # Simulate uninitialized contracts on get_admin probe so init_if_needed runs init
    for arg in "$@"; do
        if [ "$arg" = "get_admin" ]; then
            exit 1
        fi
    done
    exit 0
fi

echo "Unexpected stub stellar invocation: $*" >&2
exit 1
EOF
chmod +x "$TMP_DIR/bin/stellar"

export PATH="$TMP_DIR/bin:$PATH"
export STELLAR_INVOKE_LOG="$INVOKE_LOG"
export ADMIN_ADDRESS="GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"
export TOKEN_ADDRESS="CTOKENAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA99"

echo "1. Testing deploy-all-contracts.sh with stub CLI..."
bash "$TMP_DIR/scripts/deploy-all-contracts.sh" testnet

MANIFEST="$TMP_DIR/contract-ids-testnet.json"
if [ ! -f "$MANIFEST" ]; then
    echo "❌ Expected manifest $MANIFEST was not created" >&2
    exit 1
fi

echo "2. Validating generated manifest schema and clean contract IDs..."
jq -e '
  .network == "testnet" and
  (.deployed_at | test("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$")) and
  (.contracts | keys | sort) == [
    "delivery_contract",
    "dispute_resolution_contract",
    "escrow_contract",
    "fleet_management_contract",
    "identity_reputation_contract",
    "settlement_contract"
  ] and
  .contracts.escrow_contract == "CESCROWAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA01" and
  .contracts.delivery_contract == "CDELIVERYAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA02" and
  .contracts.dispute_resolution_contract == "CDISPUTEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA03" and
  .contracts.fleet_management_contract == "CFLEETAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA04" and
  .contracts.identity_reputation_contract == "CIDENTITYAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA05" and
  .contracts.settlement_contract == "CSETTLEMENTAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA06"
' "$MANIFEST" >/dev/null || {
    echo "❌ Manifest validation failed. Contents:" >&2
    cat "$MANIFEST" >&2
    exit 1
}

echo "3. Testing initialize-all-contracts.sh (init mode)..."
: > "$INVOKE_LOG"
bash "$TMP_DIR/scripts/initialize-all-contracts.sh" testnet

echo "4. Testing initialize-all-contracts.sh (confirm-peers mode)..."
bash "$TMP_DIR/scripts/initialize-all-contracts.sh" testnet confirm-peers

echo "5. Testing initialize-all-contracts.sh fails when a required contract key is omitted..."
jq 'del(.contracts.settlement_contract)' "$MANIFEST" > "$TMP_DIR/missing.json"
mv "$TMP_DIR/missing.json" "$MANIFEST"
if bash "$TMP_DIR/scripts/initialize-all-contracts.sh" testnet >/dev/null 2>&1; then
    echo "❌ Expected initialize-all-contracts.sh to fail when settlement_contract is missing" >&2
    exit 1
fi

echo "6. Testing initialize-all-contracts.sh rejects committed historical manifest with warning..."
cp "$REPO_ROOT/contract-ids-testnet.json" "$MANIFEST"
set +e
HIST_OUTPUT="$(bash "$TMP_DIR/scripts/initialize-all-contracts.sh" testnet 2>&1)"
HIST_STATUS=$?
set -e
if [ "$HIST_STATUS" -eq 0 ]; then
    echo "❌ Expected initialize-all-contracts.sh to reject historical manifest" >&2
    exit 1
fi
if ! echo "$HIST_OUTPUT" | grep -q "HISTORICAL MANIFEST"; then
    echo "❌ Expected historical-manifest warning in output, got:" >&2
    echo "$HIST_OUTPUT" >&2
    exit 1
fi

echo "✅ All deployment script contract tests passed."
