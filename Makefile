PROFILE := release
COVERAGE_PROFILE := dev
LOG_LEVEL := dargo=info
COVERAGE_MIN_LINES ?= 95
COVERAGE_MIN_FUNCTIONS ?= 95
COVERAGE_DIR ?= target/coverage
COVERAGE_IGNORE_REGEX := '(^|/)(psy-lsp-server/psy-lsp-vscode|psy-wasm/demo-(web|node)|psy-precompiles/src/bin|[^/]+/src/main\.rs)(/|$$)'

# Release callers override this explicitly for their target stage.
PSY_NETWORK ?= localhost
export PSY_NETWORK
export DARGO_STD_PATH := $(CURDIR)/psy-std/std.psy

check:
	@cargo check --workspace --all-targets --tests --benches --examples --bins

# Fast, deterministic Rust test entry point. Tests marked `ignore` are the
# proving/end-to-end suite and run separately through `test-slow`.
test:
	@RUST_LOG=$(LOG_LEVEL) cargo test --profile $(PROFILE) --workspace --all-targets -- --nocapture

# Expensive proving/end-to-end tests are intentionally kept out of the PR-fast path.
test-slow:
	@RUST_LOG=$(LOG_LEVEL) cargo test --profile $(PROFILE) --package dargo -- --ignored --nocapture

# Generate a local HTML report and a machine-readable LCOV report. This target
# intentionally has no threshold so it can be used to establish a baseline.
coverage:
	@mkdir -p $(COVERAGE_DIR)
	@cargo llvm-cov clean --workspace
	@RUST_LOG=$(LOG_LEVEL) cargo llvm-cov \
		--profile $(COVERAGE_PROFILE) \
		--workspace --all-targets \
		--ignore-filename-regex $(COVERAGE_IGNORE_REGEX) \
		--html --output-dir $(COVERAGE_DIR)/html
	@RUST_LOG=$(LOG_LEVEL) cargo llvm-cov report \
		--profile $(COVERAGE_PROFILE) \
		--ignore-filename-regex $(COVERAGE_IGNORE_REGEX) \
		--lcov --output-path $(COVERAGE_DIR)/lcov.info

# CI/release gate. Keep this separate from `coverage` so a baseline report can
# still be produced while a module is being brought up to the target.
coverage-ci:
	@mkdir -p $(COVERAGE_DIR)
	@cargo llvm-cov clean --workspace
	@RUST_LOG=$(LOG_LEVEL) cargo llvm-cov \
		--profile $(COVERAGE_PROFILE) \
		--workspace --all-targets \
		--ignore-filename-regex $(COVERAGE_IGNORE_REGEX) \
		--lcov --output-path $(COVERAGE_DIR)/lcov.info \
		--fail-under-lines $(COVERAGE_MIN_LINES) \
		--fail-under-functions $(COVERAGE_MIN_FUNCTIONS)

fix:
	# @cargo machete --fix
	@cargo fix --all-targets --allow-dirty --allow-staged

install:
	@cargo install --path psy-dargo-cli --locked
	@cargo install --path psy-lsp-server --locked

build:
	@RUSTFLAGS="-A warnings" cargo build --profile ${PROFILE} --bin dargo --bin psy-lsp-server

clean:
	@rm -r target

DARGO_CLI_COMPILE = RUST_LOG=$(LOG_LEVEL) ./target/${PROFILE}/dargo compile --program-dir tests --debug --entry-path
DARGO_CLI_EXECUTE = RUST_LOG=${LOG_LEVEL} ./target/${PROFILE}/dargo execute --program-dir tests --debug --entry-path
DARGO_CLI_TEST    = RUST_LOG=${LOG_LEVEL} ./target/${PROFILE}/dargo test --file

DARGO = RUST_LOG=$(LOG_LEVEL) $(CURDIR)/target/${PROFILE}/dargo
USDT_TOKEN_CONTRACT_PATH := $(CURDIR)/psy-precompiles/usdt_token
ETH_TOKEN_CONTRACT_PATH := $(CURDIR)/psy-precompiles/eth_token
TOKEN_CONTRACT_PATH := $(CURDIR)/psy-precompiles/token
WITHDRAWAL_TREE_CONTRACT_PATH := $(CURDIR)/psy-precompiles/withdrawal_tree
DEPOSIT_TREE_CONTRACT_PATH := $(CURDIR)/psy-precompiles/deposit_tree
FAUCET_CONTRACT_PATH := $(CURDIR)/psy-precompiles/faucet
COUNTER_CONTRACT_PATH := $(CURDIR)/psy-precompiles/counter
PROTOCOL_CONFIG_CONTRACT_PATH := $(CURDIR)/psy-precompiles/protocol_config

ci:
	# @$(DARGO_CLI_TEST) tests/in_mod_attr_test.psy
	# @$(DARGO_CLI_TEST) tests/should_panic_test.psy
	@$(DARGO_CLI_TEST) tests/for_if_test.psy
	@$(DARGO_CLI_TEST) tests/array_struct_modification_test.psy
	@$(DARGO_CLI_TEST) tests/conditional_assert_test.psy
	@$(DARGO_CLI_TEST) tests/guta_nullifier_calculation_test.psy
	@$(DARGO_CLI_TEST) tests/root_calculation_test.psy
	@$(DARGO_CLI_TEST) tests/imt_single_map_prove_test.psy
	@$(DARGO_CLI_TEST) tests/imt_ordering_prove_test.psy
	@$(DARGO_CLI_TEST) tests/imt_post_map_field_prove_test.psy
	@$(DARGO_CLI_TEST) tests/branch_local_assignment_test.psy
	@$(DARGO_CLI_TEST) tests/loop_variable_shadowing_test.psy
	@$(DARGO_CLI_TEST) tests/compound_assign_side_effect_index_test.psy
	@$(DARGO_CLI_TEST) tests/u32_underflow_test.psy
	@$(DARGO_CLI_TEST) tests/elseif_match_guard_gate_test.psy
	@$(DARGO_CLI_TEST) tests/scalar_struct_copy_semantics_test.psy
	@$(DARGO_CLI_TEST) tests/uint.psy
	@$(DARGO_CLI_EXECUTE) uint.psy --parameters 2,3

	@$(DARGO_CLI_COMPILE) ctx_test.psy
	@$(DARGO_CLI_COMPILE) storage_test.psy --contract-name=SimpleContract --method-names set_a set_b set_c set_d get_a get_b get_c get_d
	@$(DARGO_CLI_COMPILE) basic_ups.psy --contract-name=Contract --method-names mint transfer claim
	@$(DARGO_CLI_COMPILE) token.psy --contract-name=ContractRef --method-names mint transfer claim
	@$(DARGO_CLI_COMPILE) two_user_ups.psy --contract-name=Contract --method-names mint transfer claim
	@$(DARGO_CLI_COMPILE) rewards.psy --contract-name=ContractRef --method-names batch_claim_pm_rewards mint burn transfer claim

	@$(DARGO_CLI_EXECUTE) assert_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) keccak256_test.psy
	@$(DARGO_CLI_EXECUTE) ctx_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) logical_short_circuit.psy --parameters 0
	@$(DARGO_CLI_EXECUTE) logical_short_circuit.psy --parameters 2
	@$(DARGO_CLI_EXECUTE) inline_module_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) opcode_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) parameter_passing_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) pub_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) return_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) self_test.psy
	@$(DARGO_CLI_EXECUTE) storage_test.psy
	@$(DARGO_CLI_EXECUTE) storage_ref_test.psy
	@$(DARGO_CLI_EXECUTE) ref_type_attr_test.psy
	@$(DARGO_CLI_EXECUTE) ref_type_generic_test.psy
	@$(DARGO_CLI_EXECUTE) ref_type_nested_eq_assign_test.psy
	@$(DARGO_CLI_EXECUTE) ref_type_deep_chain_update_test.psy
	@$(DARGO_CLI_EXECUTE) associated_type_path_test.psy
	@$(DARGO_CLI_EXECUTE) trait_default_associated_type_test.psy
	@$(DARGO_CLI_EXECUTE) storage_ref_type_annotation_test.psy
	@$(DARGO_CLI_EXECUTE) ref_struct_eq_assign_test.psy
	@$(DARGO_CLI_EXECUTE) storage_u32_assign_ops_test.psy
	@$(DARGO_CLI_EXECUTE) storage_ref_index_write_sugar_test.psy
	@$(DARGO_CLI_EXECUTE) storage_ref_bracket_sugar_test.psy
	@$(DARGO_CLI_EXECUTE) eq_trait_storage_ref_test.psy
	@$(DARGO_CLI_EXECUTE) array_ref_struct_index_test.psy
	@$(DARGO_CLI_EXECUTE) array_ref_struct_bulk_assign_test.psy
	@$(DARGO_CLI_EXECUTE) storage_ref_alias_consistency_test.psy
	@$(DARGO_CLI_EXECUTE) storage_derive_only_ref_generation_test.psy
	@$(DARGO_CLI_EXECUTE) trait_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) member_call_expected_signature_test.psy
	@$(DARGO_CLI_EXECUTE) member_call_expected_signature_array_arg_test.psy
	@$(DARGO_CLI_EXECUTE) member_call_expected_signature_arity_test.psy
	@$(DARGO_CLI_EXECUTE) member_call_expected_signature_generic_receiver_test.psy
	@$(DARGO_CLI_EXECUTE) member_call_expected_signature_function_arg_test.psy
	@$(DARGO_CLI_EXECUTE) member_access_vs_member_call_test.psy
	@$(DARGO_CLI_EXECUTE) nested_array_trait_impl_test.psy
	@$(DARGO_CLI_EXECUTE) hash_test.psy
	@$(DARGO_CLI_EXECUTE) hash_two_to_one_test.psy
	@$(DARGO_CLI_EXECUTE) verify_proof_test.psy
	@$(DARGO_CLI_EXECUTE) first_class_function_test.psy
	@$(DARGO_CLI_EXECUTE) type_alias_test.psy
	@$(DARGO_CLI_EXECUTE) const_test.psy --parameters 1
	@$(DARGO_CLI_EXECUTE) while_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) for_test.psy
	@$(DARGO_CLI_EXECUTE) lambda_test.psy
	@$(DARGO_CLI_EXECUTE) generics_test.psy
	@$(DARGO_CLI_EXECUTE) polymorphism.psy
	@$(DARGO_CLI_EXECUTE) type_hint_test.psy
	@$(DARGO_CLI_EXECUTE) exp_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) array_test.psy --parameters 1,1
	@$(DARGO_CLI_EXECUTE) u32_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) tuple_test.psy
	@$(DARGO_CLI_EXECUTE) ambiguity_test.psy
	@$(DARGO_CLI_EXECUTE) match_test.psy --parameters 100
	@$(DARGO_CLI_EXECUTE) if_test.psy
	@$(DARGO_CLI_EXECUTE) block_test.psy
	@$(DARGO_CLI_EXECUTE) path_test.psy
	@$(DARGO_CLI_EXECUTE) should_panic_test.psy --parameters 2,3
	@$(DARGO_CLI_EXECUTE) basic_ups.psy --contract-name=Contract --method-names=mint --method-names=transfer --parameters 133700 --parameters 2,1000
	@$(DARGO_CLI_EXECUTE) basic_ups.psy --contract-name=Contract --method-names=mint --method-names=transfer --parameters 1000 --parameters=2,100
	@$(DARGO_CLI_EXECUTE) token.psy --contract-name=ContractRef --method-names=mint --method-names=transfer --parameters 1000 --parameters 2,100
	@$(DARGO_CLI_EXECUTE) two_user_ups.psy --contract-name=Contract --method-names=mint --method-names=transfer --parameters 1000 --parameters 2,100
	@$(DARGO_CLI_EXECUTE) check_secp_sign_test.psy
	@$(DARGO_CLI_EXECUTE) clear_entire_tree_test.psy
	@$(DARGO_CLI_EXECUTE) array_ref_multiple_fields_offset_test.psy
	@$(DARGO_CLI_TEST) tests/imt_intrinsic_test.psy

	@RUST_LOG=${LOG_LEVEL} cargo test --profile ${PROFILE} \
	       --package psy-ast \
	       --package psy-parser \
	       -- \
	       --nocapture

	@RUST_LOG=${LOG_LEVEL} cargo test --profile ${PROFILE} \
	       --package dargo \
	       artifact_name_tests \
	       -- \
	       --nocapture

	@RUST_LOG=${LOG_LEVEL} cargo test --profile ${PROFILE} \
	       --package dargo \
	       --example gen_deploy_abi_json \
	       -- \
	       --nocapture

	@RUST_LOG=${LOG_LEVEL} cargo test --profile ${PROFILE} \
	       --package dargo \
	       --example sync_privacy_fingerprints \
	       -- \
	       --nocapture

	@RUST_LOG=${LOG_LEVEL} cargo test --profile ${PROFILE} \
	       --package psy_compiler_common \
	       --package psy-sema \
	       --package psy-interpreter \
	       --package psy-package \
	       -- \
	       --nocapture

	@RUST_LOG=${LOG_LEVEL} cargo test --profile ${PROFILE} \
	       --package psy-wasm \
	       compile_source_expands_type_aliases_in_abi_layout \
	       -- \
	       --nocapture

update-snapshots:
	@cargo insta review

wasm-node:
	@wasm-pack build psy-wasm --target nodejs --${PROFILE} --out-dir pkg-node

wasm-web:
	@wasm-pack build psy-wasm --target web --${PROFILE} --out-dir pkg-web

wasm: wasm-node wasm-web

.PHONY: check test test-slow coverage coverage-ci fix build format update-snapshots wasm wasm-node wasm-web sync-privacy-fingerprints gen-abi-json gen-deploy-json

FILE                     := $(CURDIR)/tests/opcode_test.psy
PARAMETERS               := 1,2

interpret:
	@RUST_LOG=${LOG_LEVEL} ./target/${PROFILE}/dargo execute --program-dir $(dir ${FILE}) --debug --entry-path $(notdir ${FILE}) --parameters ${PARAMETERS}

# Every compile target depends on `build` so $(DARGO) is built before
# writing <contract>/target/<name>.json. Keep the explicit --method-names
# lists below aligned with psy-precompiles/precompiles.json: that order is
# the single canonical function ordering feeding gen-deploy-json. ABI generation
# sorts methods alphabetically; its list only decides which methods are present.
compile-token-contract: build
	@cd $(TOKEN_CONTRACT_PATH) && $(DARGO) compile --contract-name=PsyTokenContractRef --method-names withdraw claim_deposit mint transfer claim batch_transfer_2 batch_transfer_5 burn private_transfer private_claim claim_da_fee

compile-usdt-token-contract: build
	@cd $(USDT_TOKEN_CONTRACT_PATH) && $(DARGO) compile --contract-name=USDTTokenContractRef --method-names withdraw claim_deposit transfer claim batch_transfer_2 batch_transfer_5 burn private_transfer private_claim

compile-usdt-token-abi: build
	@cd $(USDT_TOKEN_CONTRACT_PATH) && $(DARGO) generate-abi -c USDTTokenContractRef --abi-name usdt_token --method-names withdraw claim_deposit transfer claim batch_transfer_2 batch_transfer_5 burn private_transfer private_claim

compile-eth-token-contract: build
	@cd $(ETH_TOKEN_CONTRACT_PATH) && $(DARGO) compile --contract-name=ETHTokenContractRef --method-names withdraw claim_deposit transfer claim batch_transfer_2 batch_transfer_5 burn private_transfer private_claim

# Input for `deploy-contract`. ETH gets its contract ID when it is deployed.
eth-token-package: compile-eth-token-contract
	@mkdir -p $(CURDIR)/target/packages
	@cp $(ETH_TOKEN_CONTRACT_PATH)/target/eth_token.json $(CURDIR)/target/packages/eth_token.json
	@sha256sum $(CURDIR)/target/packages/eth_token.json

compile-eth-token-abi: build
	@cd $(ETH_TOKEN_CONTRACT_PATH) && $(DARGO) generate-abi -c ETHTokenContractRef --abi-name eth_token --method-names withdraw claim_deposit transfer claim batch_transfer_2 batch_transfer_5 burn private_transfer private_claim

compile-token-abi: build
	@cd $(TOKEN_CONTRACT_PATH) && $(DARGO) generate-abi -c PsyTokenContractRef --abi-name token --method-names withdraw claim_deposit mint transfer claim batch_transfer_2 batch_transfer_5 burn private_transfer private_claim claim_da_fee

compile-withdrawal-tree-contract: build
	@cd $(WITHDRAWAL_TREE_CONTRACT_PATH) && $(DARGO) compile --contract-name=PsyWithdrawalTreeContractRef --method-names get_root get_chain_root append_withdrawal batch_append_withdrawals_2 batch_append_withdrawals_5

compile-withdrawal-tree-abi: build
	@cd $(WITHDRAWAL_TREE_CONTRACT_PATH) && $(DARGO) generate-abi -c PsyWithdrawalTreeContractRef --abi-name withdrawal_tree --method-names get_root get_chain_root append_withdrawal batch_append_withdrawals_2 batch_append_withdrawals_5

compile-deposit-tree-contract: build
	@cd $(DEPOSIT_TREE_CONTRACT_PATH) && $(DARGO) compile --contract-name=PsyDepositTreeContractRef --method-names get_root get_chain_root is_known_root set_chain_root append_leaf append_deposit batch_append_deposits_2 batch_append_deposits_5

compile-deposit-tree-abi: build
	@cd $(DEPOSIT_TREE_CONTRACT_PATH) && $(DARGO) generate-abi -c PsyDepositTreeContractRef --abi-name deposit_tree --method-names get_root get_chain_root is_known_root set_chain_root append_leaf append_deposit batch_append_deposits_2 batch_append_deposits_5

compile-faucet-contract: build
	@cd $(FAUCET_CONTRACT_PATH) && $(DARGO) compile --contract-name=PsyFaucetContractRef --method-names faucet

compile-faucet-contract-abi: build
	@cd $(FAUCET_CONTRACT_PATH) && $(DARGO) generate-abi -c PsyFaucetContractRef --abi-name faucet --method-names faucet

compile-counter-contract:
	@cd $(COUNTER_CONTRACT_PATH) && $(DARGO) compile --contract-name=PsyCounterContractRef --method-names set_value increment

compile-counter-abi:
	@cd $(COUNTER_CONTRACT_PATH) && $(DARGO) generate-abi -c PsyCounterContractRef --abi-name counter --method-names set_value increment

compile-protocol-config-contract: build
	@cd $(PROTOCOL_CONFIG_CONTRACT_PATH) && $(DARGO) compile --contract-name=ProtocolConfigRef --method-names get_multisig get_asset get_route get_schedule get_global_pause schedule cancel set_multisig set_asset set_route set_global_pause get_asset_registry designate_asset

compile-protocol-config-abi: build
	@cd $(PROTOCOL_CONFIG_CONTRACT_PATH) && $(DARGO) generate-abi -c ProtocolConfigRef --abi-name protocol_config --output-dir $(ABI_OUTPUT_DIR) --method-names get_multisig get_asset get_route get_schedule get_global_pause schedule cancel set_multisig set_asset set_route set_global_pause get_asset_registry designate_asset

PSY_NODE_DIR ?= $(CURDIR)/../psy-node
PSY_GENESIS ?= $(PSY_NODE_DIR)/psy-genesis
CIRCUITS_JSON ?= $(PSY_GENESIS)/circuits.json
GENESIS_CONTRACTS_FILE := $(PSY_GENESIS)/genesis_contracts.json
GENESIS_ABI_DIR := $(PSY_GENESIS)/abi
ABI_OUTPUT_DIR := $(CURDIR)/target/abi
PRIVACY_FINGERPRINTS_LIB := $(CURDIR)/psy-precompiles/privacy_fingerprints/src/lib.psy

sync-privacy-fingerprints:
	@test -f "$(CIRCUITS_JSON)" || { echo "error: missing circuits.json: $(CIRCUITS_JSON)"; exit 1; }
	@cargo run --profile $(PROFILE) --package dargo --example sync_privacy_fingerprints -- \
		"$(CIRCUITS_JSON)" \
		"$(PRIVACY_FINGERPRINTS_LIB)"

gen-abi-json: build
	@mkdir -p $(GENESIS_ABI_DIR) $(ABI_OUTPUT_DIR)
	@test -f "$(GENESIS_CONTRACTS_FILE)" || { echo "error: missing genesis_contracts.json: $(GENESIS_CONTRACTS_FILE)"; exit 1; }
	@test -f "$(PSY_GENESIS)/token.json" || { echo "error: missing token.json: $(PSY_GENESIS)/token.json"; exit 1; }
	@test -f "$(CIRCUITS_JSON)" || { echo "error: missing circuits.json: $(CIRCUITS_JSON)"; exit 1; }
	@# Regenerate ABI files to a separate dir (avoids overwriting compiled .json)
	@cd $(TOKEN_CONTRACT_PATH) && $(DARGO) generate-abi -c PsyTokenContractRef --abi-name token --output-dir $(ABI_OUTPUT_DIR) --method-names withdraw claim_deposit mint transfer claim batch_transfer_2 batch_transfer_5 burn private_transfer private_claim claim_da_fee
	@cd $(USDT_TOKEN_CONTRACT_PATH) && $(DARGO) generate-abi -c USDTTokenContractRef --abi-name usdt_token --output-dir $(ABI_OUTPUT_DIR) --method-names withdraw claim_deposit transfer claim batch_transfer_2 batch_transfer_5 burn private_transfer private_claim
	@cd $(ETH_TOKEN_CONTRACT_PATH) && $(DARGO) generate-abi -c ETHTokenContractRef --abi-name eth_token --output-dir $(ABI_OUTPUT_DIR) --method-names withdraw claim_deposit transfer claim batch_transfer_2 batch_transfer_5 burn private_transfer private_claim
	@cd $(DEPOSIT_TREE_CONTRACT_PATH) && $(DARGO) generate-abi -c PsyDepositTreeContractRef --abi-name deposit_tree --output-dir $(ABI_OUTPUT_DIR) --method-names get_root get_chain_root is_known_root set_chain_root append_leaf append_deposit batch_append_deposits_2 batch_append_deposits_5
	@cd $(WITHDRAWAL_TREE_CONTRACT_PATH) && $(DARGO) generate-abi -c PsyWithdrawalTreeContractRef --abi-name withdrawal_tree --output-dir $(ABI_OUTPUT_DIR) --method-names get_root get_chain_root append_withdrawal batch_append_withdrawals_2 batch_append_withdrawals_5
	@cd $(FAUCET_CONTRACT_PATH) && $(DARGO) generate-abi -c PsyFaucetContractRef --abi-name faucet --output-dir $(ABI_OUTPUT_DIR) --method-names faucet
	@cd $(PROTOCOL_CONFIG_CONTRACT_PATH) && $(DARGO) generate-abi -c ProtocolConfigRef --abi-name protocol_config --output-dir $(ABI_OUTPUT_DIR) --method-names get_multisig get_asset get_route get_schedule get_global_pause schedule cancel set_multisig set_asset set_route set_global_pause get_asset_registry designate_asset
	@# `compile` does not emit .abi.json — always source it from the freshly generated $(ABI_OUTPUT_DIR)
	@cargo run --profile $(PROFILE) --package dargo --example gen_deploy_abi_json -- \
		--genesis-contracts "$(GENESIS_CONTRACTS_FILE)" \
		--token "$(PSY_GENESIS)/token.json" \
		--circuits-path "$(CIRCUITS_JSON)" \
		"$(GENESIS_ABI_DIR)" \
		$(ABI_OUTPUT_DIR)/token.abi.json:token \
		$(ABI_OUTPUT_DIR)/protocol_config.abi.json:protocol_config \
		$(ABI_OUTPUT_DIR)/deposit_tree.abi.json:deposit_tree \
		$(ABI_OUTPUT_DIR)/withdrawal_tree.abi.json:withdrawal_tree \
		$(ABI_OUTPUT_DIR)/usdt_token.abi.json:usdt \
		$(ABI_OUTPUT_DIR)/faucet.abi.json:faucet \
		$(ABI_OUTPUT_DIR)/eth_token.abi.json:eth
	@echo "psy-genesis abi/ regenerated in $(GENESIS_ABI_DIR) and compiler metadata updated in $(CIRCUITS_JSON)"

# Sync privacy fingerprints from circuits.json, compile all precompile
# contracts, generate the psy-genesis contract artifact, then regenerate
# abi/<ContractName>.json and update circuits.json (compiler_artifact +
# precompiles). psy-genesis owns all token artifacts.
gen-deploy-json: sync-privacy-fingerprints
	@$(MAKE) build \
		compile-token-contract compile-usdt-token-contract compile-eth-token-contract \
		compile-deposit-tree-contract compile-withdrawal-tree-contract \
		compile-faucet-contract compile-protocol-config-contract
	@mkdir -p $(PSY_GENESIS) $(GENESIS_ABI_DIR)
	@test -f $(TOKEN_CONTRACT_PATH)/target/token.json || { echo "error: missing compiled token artifact: $(TOKEN_CONTRACT_PATH)/target/token.json"; exit 1; }
	@cp $(TOKEN_CONTRACT_PATH)/target/token.json $(PSY_GENESIS)/token.json
	@echo "refreshed $(PSY_GENESIS)/token.json from compiled token artifact"
	@# Fingerprints must come from the consuming node, not dargo's pinned prover.
	@cd "$(PSY_NODE_DIR)" && cargo run --locked --release -p psy_dev_cli --example gen_genesis_deployments -- \
		"$(abspath $(GENESIS_CONTRACTS_FILE))" \
		$(TOKEN_CONTRACT_PATH)/target/token.json \
		$(PROTOCOL_CONFIG_CONTRACT_PATH)/target/protocol_config.json \
		$(DEPOSIT_TREE_CONTRACT_PATH)/target/deposit_tree.json \
		$(WITHDRAWAL_TREE_CONTRACT_PATH)/target/withdrawal_tree.json \
		$(USDT_TOKEN_CONTRACT_PATH)/target/usdt_token.json \
		$(FAUCET_CONTRACT_PATH)/target/faucet.json \
		$(ETH_TOKEN_CONTRACT_PATH)/target/eth_token.json
	@$(MAKE) gen-abi-json
	@echo "psy-genesis contract artifact + abi/ + compiler provenance regenerated"
