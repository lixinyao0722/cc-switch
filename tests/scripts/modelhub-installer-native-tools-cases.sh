# Sourced by the installer suite. All installation state is isolated in TEST_TMP.
native_tools_assert_app_owned() {
  "$TEST_NODE_BIN" --input-type=module - "$1" <<'JS'
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { parse } from 'smol-toml';
const config = parse(readFileSync(process.argv[2], 'utf8'));
assert(!('computer-use' in (config.mcp_servers ?? {})), 'installer pinned the Computer Use launcher');
assert(!('node_repl' in (config.mcp_servers ?? {})), 'installer pinned the Node REPL launcher');
assert(!('computer-use@openai-bundled' in (config.plugins ?? {})), 'installer opted into Computer Use');
JS
}

native_tools_write_legacy_config() {
  cat >"$1" <<'TOML'
model = "old-model"
[plugins."computer-use@openai-bundled"]
enabled = false
[plugins."browser@openai-bundled"]
enabled = true
[mcp_servers.computer-use]
args = ["mcp"]
command = "./Codex Computer Use.app/Contents/SharedSupport/SkyComputerUseClient.app/Contents/MacOS/SkyComputerUseClient"
cwd = "."
enabled = true
[mcp_servers.node_repl]
command = "/Applications/ChatGPT.app/Contents/Resources/cua_node/bin/node_repl"
[mcp_servers.node_repl.env]
BROWSER_USE_AVAILABLE_BACKENDS = "chrome,iab"
BROWSER_USE_CODEX_APP_BUILD_FLAVOR = "prod"
[mcp_servers.codex_app]
command = "/custom/app-tools"
enabled_tools = ["automation_update", "read_thread"]
TOML
}

test_native_tools_fresh_install_uses_app_configuration() {
  local case_dir="$TEST_TMP/native-tools-fresh"
  mkdir -p "$case_dir"
  install_golden_codex_config "$GOLDEN_CODEX_CONFIG" "$case_dir/config.toml" "$case_dir"
  native_tools_assert_app_owned "$case_dir/config.toml"
}

test_native_tools_merge_cleans_legacy_and_preserves_app_choices() {
  local case_dir="$TEST_TMP/native-tools-legacy"
  mkdir -p "$case_dir"
  native_tools_write_legacy_config "$case_dir/input.toml"
  merge_codex_config "$case_dir/input.toml" "$GOLDEN_CODEX_CONFIG" "$case_dir/output.toml" "$case_dir" 1
  merge_codex_config "$case_dir/output.toml" "$GOLDEN_CODEX_CONFIG" "$case_dir/repeated.toml" "$case_dir" 1
  "$TEST_NODE_BIN" --input-type=module - "$case_dir/input.toml" "$case_dir/output.toml" "$case_dir/repeated.toml" <<'JS'
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { parse } from 'smol-toml';
const [old, next, repeated] = process.argv.slice(2).map(p => parse(readFileSync(p, 'utf8')));
assert.deepEqual(next.plugins, old.plugins, 'merge changed user plugin choices');
assert.deepEqual(Object.keys(next.mcp_servers), ['codex_app'], 'legacy launchers survived migration');
assert.deepEqual(next.mcp_servers.codex_app, old.mcp_servers.codex_app, 'app tool allowlist changed');
assert.deepEqual(next, repeated, 'migration is not semantically idempotent');
JS
}

test_native_tools_merge_preserves_custom_launchers() {
  local case_dir="$TEST_TMP/native-tools-custom"
  mkdir -p "$case_dir"
  native_tools_write_legacy_config "$case_dir/input.toml"
  /usr/bin/sed -i '' \
    -e 's#command = "./Codex Computer Use.app.*#command = "/custom/computer-use"#' \
    -e 's#BROWSER_USE_AVAILABLE_BACKENDS = "chrome,iab"#BROWSER_USE_AVAILABLE_BACKENDS = "edge"#' \
    "$case_dir/input.toml"
  merge_codex_config "$case_dir/input.toml" "$GOLDEN_CODEX_CONFIG" "$case_dir/output.toml" "$case_dir" 1
  "$TEST_NODE_BIN" --input-type=module - "$case_dir/input.toml" "$case_dir/output.toml" <<'JS'
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { parse } from 'smol-toml';
const [old, next] = process.argv.slice(2).map(p => parse(readFileSync(p, 'utf8')));
assert.deepEqual(next.mcp_servers, old.mcp_servers, 'merge replaced custom native tools');
assert.deepEqual(next.plugins, old.plugins, 'merge replaced plugin choices');
JS
}

test_native_tools_transaction_migration_rolls_back() {
  local case_dir="$TEST_TMP/native-tools-transaction"
  local config_path
  local before
  prepare_transaction_case "$case_dir"
  config_path="$case_dir/home/.codex/config.toml"
  export CC_SWITCH_INSTALLER_TEST_OVERWRITE_CODEX_CONFIG_CHOICE=''
  native_tools_write_legacy_config "$config_path"
  before="$(managed_state_digest "$case_dir")"
  perform_install >"$case_dir/output" 2>&1
  /usr/bin/sqlite3 "$case_dir/home/.cc-switch/cc-switch.db" \
    "SELECT json_extract(settings_config, '$.config') FROM providers WHERE id='bytedance-modelhub-official-cli' AND app_type='codex';" \
    >"$case_dir/provider.toml"
  "$TEST_NODE_BIN" --input-type=module - "$config_path" "$case_dir/provider.toml" <<'JS'
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { parse } from 'smol-toml';
const config = parse(readFileSync(process.argv[2], 'utf8'));
assert.deepEqual(Object.keys(config.mcp_servers), ['codex_app'], 'transaction kept legacy launchers');
assert.equal(config.plugins['computer-use@openai-bundled'].enabled, false);
const provider = parse(readFileSync(process.argv[3], 'utf8'));
assert.deepEqual(provider.plugins, config.plugins, 'App startup would lose plugin preferences from provider snapshot');
assert.deepEqual(provider.mcp_servers, config.mcp_servers, 'App startup would lose custom MCP from provider snapshot');
assert.equal(provider.model_providers.custom.base_url, 'https://aidp.bytedance.net/api/modelhub/online', 'provider snapshot must retain real upstream');
JS
  rollback_latest >"$case_dir/rollback-output" 2>&1
  assert_equals "$(managed_state_digest "$case_dir")" "$before"
}

test_native_tools_merge_preserves_uncertain_blocks() {
  local case_dir="$TEST_TMP/native-tools-uncertain"
  local variant
  mkdir -p "$case_dir"
  for variant in disabled extra child array-child quoted comment; do
    native_tools_write_legacy_config "$case_dir/input.toml"
    case "$variant" in
      disabled) /usr/bin/sed -i '' '/^enabled = true$/s/true/false/' "$case_dir/input.toml" ;;
      extra) /usr/bin/sed -i '' '/^cwd = /a\
startup_timeout_sec = 45
' "$case_dir/input.toml" ;;
      child) printf '%s\n' '[mcp_servers.computer-use.env]' 'CUSTOM = "keep"' >>"$case_dir/input.toml" ;;
      array-child) printf '%s\n' '[[mcp_servers.computer-use.filters]]' 'name = "keep"' >>"$case_dir/input.toml" ;;
      quoted) /usr/bin/sed -i '' 's/\[mcp_servers.computer-use\]/[mcp_servers."computer-use"]/' "$case_dir/input.toml" ;;
      comment) /usr/bin/sed -i '' '/^cwd = /s/$/ # personalized/' "$case_dir/input.toml" ;;
    esac
    merge_codex_config "$case_dir/input.toml" "$GOLDEN_CODEX_CONFIG" "$case_dir/output.toml" "$case_dir" 1
    "$TEST_NODE_BIN" --input-type=module - "$case_dir/input.toml" "$case_dir/output.toml" <<'JS'
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { parse } from 'smol-toml';
const [old, next] = process.argv.slice(2).map(p => parse(readFileSync(p, 'utf8')));
assert.deepEqual(next.mcp_servers['computer-use'], old.mcp_servers['computer-use'], 'uncertain block was removed');
JS
  done
}

test_native_tools_package_rejects_runtime_overrides() {
  local case_dir="$TEST_TMP/native-tools-package"
  local header
  mkdir -p "$case_dir"
  for header in '[mcp_servers.computer-use]' '[mcp_servers.node_repl]' '[plugins."computer-use@openai-bundled"]' '[mcp_servers."node_repl"]'; do
    cp "$GOLDEN_CODEX_CONFIG" "$case_dir/config.toml"
    printf '%s\n' "$header" 'enabled = true' >>"$case_dir/config.toml"
    assert_command_fails validate_golden_codex_template "$case_dir/config.toml"
  done
}

run_test 'native tools fresh install uses App-owned configuration' test_native_tools_fresh_install_uses_app_configuration
run_test 'native tools merge removes legacy overrides and preserves App choices' test_native_tools_merge_cleans_legacy_and_preserves_app_choices
run_test 'native tools merge preserves custom launchers and environment' test_native_tools_merge_preserves_custom_launchers
run_test 'native tools migration transaction restores original state on rollback' test_native_tools_transaction_migration_rolls_back
run_test 'native tools merge preserves disabled extended nested and quoted blocks' test_native_tools_merge_preserves_uncertain_blocks
run_test 'native tools package rejects App runtime overrides' test_native_tools_package_rejects_runtime_overrides
