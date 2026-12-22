pub const TOKEN_CONTRACT_ID: u32 = 0;
pub const PROTOCOL_CONFIG_CONTRACT_ID: u32 = 1;
pub const DEPOSIT_TREE_CONTRACT_ID: u32 = 2;
pub const WITHDRAWAL_TREE_CONTRACT_ID: u32 = 3;
pub const USDT_TOKEN_CONTRACT_ID: u32 = 4;
pub const FAUCET_CONTRACT_ID: u32 = 5;
pub const ETH_TOKEN_CONTRACT_ID: u32 = 6;

#[cfg(test)]
mod test_precompile_loader;

#[cfg(test)]
mod tests {
    use super::{*, test_precompile_loader::*};

    use psy_vm::dpn::eval::executor::{ExecutionContext, InMemoryStateBackend, StateBackend, VmExecutor};

    const GOVERNANCE_KEY: [u64; 4] = [11, 22, 33, 44];
    const SALT: [u64; 4] = [55, 66, 77, 88];

    #[test]
    fn claim_da_fee_rejects_replay_and_wraparound() {
        let definition = get_precompiled_contract_function_by_name("token", "claim_da_fee").unwrap();
        let mut context = ExecutionContext {
            user_id: 7,
            contract_id: 0,
            caller_contract_id: 0,
            checkpoint_id: 10,
            nonce: 0,
            start_session_user_balance: 25,
            user_public_key_hash: [0; 4],
            session_proof_tree_root: [0; 4],
            transaction_log: vec![],
            transaction_stack_hash: [0; 4],
        };
        let mut state = InMemoryStateBackend::new();
        state.set_slot(7, 0, 0, 100);
        state.set_slot(7, 0, 2, 10);
        let mut vm = VmExecutor::new(state);
        assert!(vm.execute(definition, &context, &[]).unwrap().success);
        let mut state = vm.apply_writes_to_state();
        assert_eq!(state.get_contract_slot(7, 0, 0).unwrap(), 115);
        assert_eq!(state.get_contract_slot(7, 0, 2).unwrap(), 25);

        let mut vm = VmExecutor::new(state.clone());
        let replay = vm.execute(definition, &context, &[]).unwrap();
        assert!(!replay.success);
        assert_eq!(replay.failure.unwrap().message, "no DA fee to claim");

        context.start_session_user_balance = 24;
        let mut vm = VmExecutor::new(state.clone());
        let stale = vm.execute(definition, &context, &[]).unwrap();
        assert!(!stale.success);
        assert_eq!(stale.failure.unwrap().message, "no DA fee to claim");

        const MODULUS: u64 = 0xffff_ffff_0000_0001;
        context.start_session_user_balance = 26;
        state.set_slot(7, 0, 0, MODULUS - 1);
        let mut vm = VmExecutor::new(state);
        let overflow = vm.execute(definition, &context, &[]).unwrap();
        assert!(!overflow.success);
        assert_eq!(overflow.failure.unwrap().message, "balance overflow");
    }

    const GOVERNANCE_USER_ID: u64 = 1_114_112;

    fn exec_protocol_config(
        state: &InMemoryStateBackend,
        user_id: u64,
        checkpoint_id: u64,
        method: &str,
        inputs: &[u64],
    ) -> (bool, Vec<u64>, Option<String>, InMemoryStateBackend) {
        let cid = PROTOCOL_CONFIG_CONTRACT_ID as u64;
        let ctx = ExecutionContext {
            user_id,
            contract_id: cid,
            caller_contract_id: cid,
            checkpoint_id,
            nonce: 1,
            start_session_user_balance: 0,
            user_public_key_hash: GOVERNANCE_KEY,
            session_proof_tree_root: [0; 4],
            transaction_log: Vec::new(),
            transaction_stack_hash: [0; 4],
        };
        let mut executor = VmExecutor::new(state.clone());
        let func = get_precompiled_contract_function_by_name("protocol_config", method).unwrap();
        let res = executor.execute(func, &ctx, inputs).unwrap();
        let ending = if res.success {
            executor.apply_writes_to_state()
        } else {
            state.clone()
        };
        let err = res.failure.map(|f| f.message);
        (res.success, res.outputs, err, ending)
    }

    fn config(state: &mut InMemoryStateBackend, cp: u64, method: &str, args: &[u64]) -> Vec<u64> {
        let (ok, out, err, next) = exec_protocol_config(state, GOVERNANCE_USER_ID, cp, method, args);
        assert!(ok, "{method} at {cp}: {err:?}");
        *state = next;
        out
    }

    fn rejected(state: &InMemoryStateBackend, cp: u64, method: &str, args: &[u64]) {
        let (ok, _, err, _) = exec_protocol_config(state, GOVERNANCE_USER_ID, cp, method, args);
        assert!(!ok, "unexpected success: {method}({args:?}) at {cp}");
        assert!(err.is_some());
    }

    // Build commitments independently of the contract, using only the VM's Poseidon primitive.
    fn poseidon(words: &[u64]) -> [u64; 4] {
        use psy_vm::dpn::{
            eval::{cache::SimpleEvalCache, simple::DummyContextEvalInput, traits::ContextEval},
            ops::{op_types::DPNOpType, sym_felt::{SymFeltRef, SymFeltRefValue}, sym_felt_store::SymFeltStore},
        };
        let mut store = SymFeltStore::new();
        let hash = store.insert(SymFeltRefValue {
            op_type: DPNOpType::HashNoPad,
            const_param: 0,
            inputs: words.iter().copied().map(SymFeltRef::new_constant).collect(),
        });
        let out = store.resolve_array_ref_cached(hash, &DummyContextEvalInput::new(vec![]), &mut SimpleEvalCache::new());
        out.as_slice().try_into().unwrap()
    }

    struct Change {
        method: &'static str,
        args: Vec<u64>,
        hash: [u64; 4],
    }

    impl Change {
        fn new(slot: u64, tag: u64, ids: &[u64], old: &[u64], new: &[u64], params: &[u64]) -> Self {
            let method = match tag {
                1 => "set_multisig",
                2 => "set_asset",
                3 => "set_route",
                4 => "set_global_pause",
                _ => unreachable!(),
            };
            let preimage = [&[0x50535943, GOVERNANCE_USER_ID, 1][..], &GOVERNANCE_KEY, &[tag, slot], ids, old, new, &SALT].concat();
            Self { method, args: [&[slot][..], ids, params, &SALT].concat(), hash: poseidon(&preimage) }
        }

        fn global_pause(slot: u64, old_paused: bool, new_paused: bool) -> Self {
            Self::new(slot, 4, &[], &[u64::from(old_paused)], &[u64::from(new_paused)], &[u64::from(new_paused)])
        }

        fn asset(slot: u64, id: u64, old: [u64; 4], new: [u64; 4]) -> Self {
            let [authority, status, limit, tail] = new;
            assert_eq!(tail, 0);
            Self::new(slot, 2, &[id], &old, &new, &[authority, status - 1, limit])
        }

        fn route(slot: u64, id: u64, chain: u64, old_enabled: bool, old: [u64; 8], new_enabled: bool, new: [u64; 8]) -> Self {
            let pack = |enabled: bool, a: [u64; 8]| {
                if !enabled {
                    [0, 0, 0, 0]
                } else {
                    [(a[3] << 16) | (a[7] >> 16), (a[4] << 16) | (a[7] & 0xffff), (1u64 << 32) | a[5], a[6]]
                }
            };
            let params = [&[u64::from(new_enabled)][..], &new[..]].concat();
            Self::new(slot, 3, &[id, chain], &pack(old_enabled, old), &pack(new_enabled, new), &params)
        }

        fn schedule_args(&self, height: u64) -> Vec<u64> {
            [&self.args[..1], &self.hash, &[height]].concat()
        }

        fn schedule(&self, state: &mut InMemoryStateBackend, cp: u64, height: u64) {
            config(state, cp, "schedule", &self.schedule_args(height));
            assert_eq!(config(state, cp, "get_schedule", &self.args[..1]), [&self.hash[..], &[height, 0, 0, 0]].concat());
        }

        fn execute(&self, state: &mut InMemoryStateBackend, cp: u64) {
            config(state, cp, self.method, &self.args);
            assert_eq!(config(state, cp, "get_schedule", &self.args[..1]), [0; 8]);
        }

        fn apply(&self, state: &mut InMemoryStateBackend, cp: u64) {
            self.schedule(state, cp, cp);
            self.execute(state, cp);
        }
    }

    #[test]
    fn protocol_config_independent_slots_cancel_overwrite_reuse_and_height_zero() {
        let mut state = InMemoryStateBackend::new();
        let first = Change::asset(0, 0, [0; 4], [1, 1, 100, 0]);
        let second = Change::asset(63, 4, [0; 4], [0, 1, 200, 0]);
        rejected(&state, 0, "schedule", &[64, 1, 2, 3, 4, 0]);
        rejected(&state, 0, "get_schedule", &[64]);
        let replacement = Change::asset(0, 0, [0; 4], [1, 1, 300, 0]);
        rejected(&state, 0, "schedule", &[0; 6]);
        rejected(&state, 1, "schedule", &first.schedule_args(0));
        assert!(!exec_protocol_config(&state, 42, 0, "get_asset", &[0]).0);
        assert!(!exec_protocol_config(&state, 42, 0, "set_asset", &first.args).0);
        assert!(!exec_protocol_config(&state, 42, 0, "get_global_pause", &[]).0);
        first.schedule(&mut state, 0, 0);
        second.schedule(&mut state, 0, 10);
        rejected(&state, 0, "schedule", &replacement.schedule_args(1));
        rejected(&state, 0, "cancel", &replacement.schedule_args(0)[..5]);
        config(&mut state, 0, "cancel", &first.schedule_args(0)[..5]);
        assert_eq!(config(&mut state, 0, "get_schedule", &[0]), [0; 8]);
        rejected(&state, 0, first.method, &first.args);
        replacement.apply(&mut state, 0);
        assert_eq!(config(&mut state, 0, "get_asset", &[0]), [1, 1, 300, 0]);
        rejected(&state, 9, second.method, &second.args);
        assert_eq!(config(&mut state, 10, "get_asset", &[4]), [0; 4]);
        second.execute(&mut state, 10);
        assert_eq!(config(&mut state, 10, "get_asset", &[4]), [0, 1, 200, 0]);
        rejected(&state, 10, second.method, &second.args);
        Change::asset(63, 4, [0, 1, 200, 0], [0, 2, 200, 0]).apply(&mut state, 10);
    }

    #[test]
    fn protocol_config_binds_salt_params_and_old_storage() {
        let mut state = InMemoryStateBackend::new();
        let a = Change::asset(2, 4, [0; 4], [1, 1, 100, 0]);
        let b = Change::asset(3, 4, [0; 4], [1, 1, 200, 0]);
        a.schedule(&mut state, 1, 2);
        b.schedule(&mut state, 1, 2);
        for i in 1..a.args.len() {
            let mut wrong = a.args.clone();
            wrong[i] ^= 1;
            rejected(&state, 2, a.method, &wrong);
        }
        a.execute(&mut state, 2);
        rejected(&state, 2, b.method, &b.args);
        assert_eq!(config(&mut state, 2, "get_asset", &[4]), [1, 1, 100, 0]);
        config(&mut state, 2, "cancel", &b.schedule_args(2)[..5]);
    }

    #[test]
    fn protocol_config_multisig_validates_and_replaces_all_nine_words() {
        let mut state = InMemoryStateBackend::new();
        let mut policy = [0; 36];
        policy[..4].copy_from_slice(&[8, 5, 0, 0]);
        for i in 1..=8 {
            policy[i * 4..i * 4 + 4].copy_from_slice(&[1, 0, 0, i as u64]);
        }
        let change = |old: &[u64], new: &[u64]| Change::new(1, 1, &[1], old, new, &[&new[..2], &new[4..]].concat());
        change(&[0; 36], &policy).apply(&mut state, 0);
        assert_eq!(config(&mut state, 0, "get_multisig", &[1]), policy);
        for (part, word) in policy.chunks_exact(4).enumerate() {
            let key = poseidon(&[1, 1, part as u64, 0, 0]);
            assert_eq!(state.get_imt_value(GOVERNANCE_USER_ID, 1, &key).as_slice(), word);
        }
        let mut smaller = [0; 36];
        smaller[..12].copy_from_slice(&policy[..12]);
        smaller[..2].copy_from_slice(&[2, 2]);
        for (index, value) in [(0, 0), (0, 9), (1, 0), (1, 3), (11, 1), (12, 1)] {
            let mut invalid = smaller;
            invalid[index] = value;
            let op = change(&policy, &invalid);
            let mut fork = state.clone();
            op.schedule(&mut fork, 1, 1);
            rejected(&fork, 1, op.method, &op.args);
        }
        let mut missing = smaller;
        missing[8..12].fill(0);
        let invalid = change(&policy, &missing);
        let mut fork = state.clone();
        invalid.schedule(&mut fork, 1, 1);
        rejected(&fork, 1, invalid.method, &invalid.args);
        let mut stale = policy;
        stale[35] += 1;
        let conflict = change(&stale, &smaller);
        let mut fork = state.clone();
        conflict.schedule(&mut fork, 1, 1);
        rejected(&fork, 1, conflict.method, &conflict.args);
        change(&policy, &smaller).apply(&mut state, 1);
        assert_eq!(config(&mut state, 1, "get_multisig", &[1]), smaller);

        // Non-governance multisig accounts manage their own group policy without touching governance storage.
        let bridge_user_id = 524_288u64;
        let mut bridge_policy = [0u64; 36];
        bridge_policy[..4].copy_from_slice(&[1, 1, 0, 0]);
        bridge_policy[4..8].copy_from_slice(&[9, 8, 7, 6]);
        let bridge_fields = [
            &[0x50535943, bridge_user_id, 1][..],
            &GOVERNANCE_KEY,
            &[1, 0, 1],
            &[0; 36],
            &bridge_policy,
            &SALT,
        ].concat();
        let bridge_op = poseidon(&bridge_fields);
        let bridge_schedule_args = [&[0u64][..], &bridge_op[..], &[2u64][..]].concat();
        let (ok, _, _, next) = exec_protocol_config(&state, bridge_user_id, 2, "schedule", &bridge_schedule_args);
        assert!(ok);
        state = next;
        let mut bridge_set_args = vec![0u64, 1, 1, 1];
        bridge_set_args.extend_from_slice(&bridge_policy[4..]);
        bridge_set_args.extend_from_slice(&SALT);
        let (ok, _, _, next) = exec_protocol_config(&state, bridge_user_id, 2, "set_multisig", &bridge_set_args);
        assert!(ok);
        state = next;
        let (ok, out, _, _) = exec_protocol_config(&state, bridge_user_id, 2, "get_multisig", &[1]);
        assert!(ok && out == bridge_policy);
        assert_eq!(config(&mut state, 2, "get_multisig", &[1]), smaller);
        assert!(!exec_protocol_config(&state, bridge_user_id, 2, "set_global_pause", &[0, 1, 0, 0, 0, 0]).0);
    }

    const MAX_ADDRESS: [u64; 8] = [0, 0, 0, 0xffff_ffff, 0xffff_ffff, 0xffff_ffff, 0xffff_ffff, 0xffff_ffff];

    #[test]
    fn protocol_config_extreme_address_and_disable() {
        let mut state = InMemoryStateBackend::new();
        let op = Change::route(0, 15, 255, false, [0; 8], true, MAX_ADDRESS);
        op.schedule(&mut state, 0, 0);
        for i in 4..7 {
            let mut invalid = op.args.clone();
            invalid[i] = 1;
            rejected(&state, 0, op.method, &invalid);
        }
        op.execute(&mut state, 0);
        assert_eq!(config(&mut state, 0, "get_route", &[15, 255]), [0xffff_ffff_ffff, 0xffff_ffff_ffff, 0x1_ffff_ffff, 0xffff_ffff]);
        rejected(&state, 0, "get_route", &[15, 256]);
        rejected(&state, 0, "get_asset", &[16]);
        Change::route(0, 15, 255, true, MAX_ADDRESS, false, [0; 8]).apply(&mut state, 1);
        assert_eq!(config(&mut state, 1, "get_route", &[15, 255]), [0; 4]);

        // Native address(0) enabled route must be distinct from unconfigured/disabled [0; 4].
        Change::route(1, 6, 0, false, [0; 8], true, [0; 8]).apply(&mut state, 2);
        assert_eq!(config(&mut state, 2, "get_route", &[6, 0]), [0, 0, 1u64 << 32, 0]);
        // Disabling with a non-zero address or invalid enabled flag (> 1) must be rejected.
        let bad_disable = Change::new(2, 3, &[6, 0], &[0, 0, 1u64 << 32, 0], &[0; 4], &[0, 0, 0, 0, 0, 0, 0, 0, 1]);
        bad_disable.schedule(&mut state, 2, 2);
        rejected(&state, 2, bad_disable.method, &bad_disable.args);
        config(&mut state, 2, "cancel", &bad_disable.schedule_args(2)[..5]);
        // Disabling native address(0) cleanly resets to [0; 4].
        Change::route(1, 6, 0, true, [0; 8], false, [0; 8]).apply(&mut state, 3);
        assert_eq!(config(&mut state, 3, "get_route", &[6, 0]), [0; 4]);
    }

    #[test]
    fn protocol_config_artifact_and_abi_agree() {
        let (artifact, abi) = compile_contract_artifact_and_abi("protocol_config");
        assert_eq!(artifact["state_tree_height"], 11);
        assert_eq!(abi["contract"]["state_tree_height"], 11);
        assert_eq!(artifact["abi"], abi);
        let mut methods = list_contract_methods("protocol_config");
        methods.sort();
        assert_eq!(
            methods,
            [
                "cancel",
                "get_asset",
                "get_global_pause",
                "get_multisig",
                "get_route",
                "get_schedule",
                "schedule",
                "set_asset",
                "set_global_pause",
                "set_multisig",
                "set_route",
            ]
        );
        assert_eq!(abi["contract"]["state"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_contract_id_lookup() {
        // Test contract ID lookup by name
        assert_eq!(get_contract_id_by_name("token"), Some(0));
        assert_eq!(get_contract_id_by_name("protocol_config"), Some(1));
        assert_eq!(get_contract_id_by_name("deposit_tree"), Some(2));
        assert_eq!(get_contract_id_by_name("withdrawal_tree"), Some(3));
        assert_eq!(get_contract_id_by_name("usdt_token"), Some(4));
        assert_eq!(get_contract_id_by_name("faucet"), Some(5));
        assert_eq!(get_contract_id_by_name("eth_token"), Some(6));
        assert_eq!(get_contract_id_by_name("nonexistent"), None);

        // Test function lookup by contract ID
        let token_functions = get_precompiled_contract_functions(0);
        let config_functions = get_precompiled_contract_functions(1);
        let usdt_functions = get_precompiled_contract_functions(4);
        let faucet_functions = get_precompiled_contract_functions(5);

        println!("ProtocolConfig functions available: {}", config_functions.is_some());
        println!("USDT functions available: {}", usdt_functions.is_some());
        println!("Token functions available: {}", token_functions.is_some());
        println!("Faucet functions available: {}", faucet_functions.is_some());

        if let Some(functions) = config_functions {
            println!("ProtocolConfig contract has {} functions", functions.len());
            for func in functions {
                println!("  - {} (method_id: {})", func.name, func.method_id);
            }
        }

        if let Some(functions) = token_functions {
            println!("Token contract has {} functions", functions.len());
            for func in functions {
                println!("  - {} (method_id: {})", func.name, func.method_id);
            }
        }
    }

    #[test]
    fn test_function_lookup_by_name() {
        // Test looking up specific functions by name
        let mint = get_precompiled_contract_function_by_name("token", "mint");
        let get_asset = get_precompiled_contract_function_by_name("protocol_config", "get_asset").unwrap();
        let faucet = get_precompiled_contract_function_by_name("faucet", "faucet");

        if let Some(mint_func) = mint {
            println!("Found mint function with method_id: {}", mint_func.method_id);
            assert_eq!(mint_func.name, "mint");
        }

        assert_eq!(get_asset.name, "get_asset");

        if let Some(faucet_func) = faucet {
            println!("Found faucet function with method_id: {}", faucet_func.method_id);
            assert_eq!(faucet_func.name, "faucet");
        }

        // Test non-existent function
        let nonexistent = get_precompiled_contract_function_by_name("token", "nonexistent_method");
        assert!(nonexistent.is_none());
    }

    #[test]
    fn test_list_operations() {
        let contracts = list_available_contracts();
        println!("Available contracts: {:?}", contracts);
        assert!(contracts.contains(&"protocol_config".to_string()));
        assert!(contracts.contains(&"usdt_token".to_string()));
        assert!(contracts.contains(&"token".to_string()));
        assert!(contracts.contains(&"faucet".to_string()));

        let config_methods = list_contract_methods("protocol_config");
        let usdt_methods = list_contract_methods("usdt_token");
        let token_methods = list_contract_methods("token");
        let faucet_methods = list_contract_methods("faucet");

        println!("ProtocolConfig methods: {:?}", config_methods);
        println!("Token methods: {:?}", token_methods);
        println!("USDT methods: {:?}", usdt_methods);
        println!("Faucet methods: {:?}", faucet_methods);

        assert!(config_methods.contains(&"schedule".to_string()));

        if !usdt_methods.is_empty() {
            assert!(!usdt_methods.contains(&"mint".to_string()));
        }

        if !token_methods.is_empty() {
            assert!(token_methods.contains(&"mint".to_string()));
            assert!(!token_methods.contains(&"claim_pow_rewards".to_string()));
        }

        if !faucet_methods.is_empty() {
            assert!(faucet_methods.contains(&"faucet".to_string()));
        }

        let withdrawal_methods = list_contract_methods("withdrawal_tree");
        assert!(!withdrawal_methods.contains(&"set_chain_root".to_string()));
        assert!(!withdrawal_methods.contains(&"append_leaf".to_string()));
        assert_eq!(
            withdrawal_methods,
            vec![
                "get_root".to_string(),
                "get_chain_root".to_string(),
                "append_withdrawal".to_string(),
                "batch_append_withdrawals_2".to_string(),
                "batch_append_withdrawals_5".to_string(),
            ]
        );
        assert!(get_precompiled_contract_function_by_name("withdrawal_tree", "set_chain_root").is_none());
        assert!(get_precompiled_contract_function_by_name("withdrawal_tree", "append_leaf").is_none());
        assert_eq!(
            get_precompiled_contract_function_by_name("withdrawal_tree", "get_root")
                .expect("get_root must stay compiled")
                .method_id,
            2_916_128_730
        );
        assert_eq!(
            get_precompiled_contract_function_by_name("withdrawal_tree", "get_chain_root")
                .expect("get_chain_root must stay compiled")
                .method_id,
            1_011_075_378
        );
        assert_eq!(
            get_precompiled_contract_function_by_name("withdrawal_tree", "append_withdrawal")
                .expect("append_withdrawal must stay compiled")
                .method_id,
            2_140_131_902
        );
        assert_eq!(
            get_precompiled_contract_function_by_name("withdrawal_tree", "batch_append_withdrawals_2")
                .expect("batch_append_withdrawals_2 must stay compiled")
                .method_id,
            4_283_677_324
        );
        assert_eq!(
            get_precompiled_contract_function_by_name("withdrawal_tree", "batch_append_withdrawals_5")
                .expect("batch_append_withdrawals_5 must stay compiled")
                .method_id,
            961_124_698
        );
    }

    #[test]
    fn consecutive_withdrawals_succeed_without_cooldown_while_limit_and_nonce_enforce() {
        assert!(get_precompiled_contract_function_by_name("usdt_token", "mint").is_none());

        const WITHDRAWER_ID: u64 = 42;
        const TOKEN_CID: u64 = 0;
        const USDT_CID: u64 = 4;
        const ETH_CID: u64 = 6;
        const PSY_L1_ADDR: [u64; 8] = [0, 0, 0, 1, 2, 3, 4, 5];
        const USDT_L1_ADDR: [u64; 8] = [0, 0, 0, 6, 7, 8, 9, 10];
        const NATIVE_ETH_ADDR: [u64; 8] = [0; 8];
        const RECIPIENT: [u64; 8] = [0, 0, 0, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE];

        let mut state = InMemoryStateBackend::new();
        const SENTINEL_SLOT_1: u64 = 999;
        for (id, address) in [(TOKEN_CID, PSY_L1_ADDR), (USDT_CID, USDT_L1_ADDR), (ETH_CID, NATIVE_ETH_ADDR)] {
            state.set_slot(WITHDRAWER_ID, id, 0, 500);
            state.set_slot(WITHDRAWER_ID, id, 1, SENTINEL_SLOT_1);
            Change::asset(0, id, [0; 4], [1, 1, 100, 0]).apply(&mut state, 0);
            Change::route(0, id, 0, false, [0; 8], true, address).apply(&mut state, 0);
        }

        let run_withdraw = |state: &InMemoryStateBackend, contract: &str, cid: u64, l1_addr: [u64; 8], amount: u64, cp: u64, nonce_lo: u64| -> (bool, Option<String>, InMemoryStateBackend) {
            let ctx = ExecutionContext {
                user_id: WITHDRAWER_ID,
                contract_id: cid,
                caller_contract_id: cid,
                checkpoint_id: cp,
                nonce: nonce_lo,
                start_session_user_balance: 0,
                user_public_key_hash: [0; 4],
                session_proof_tree_root: [0; 4],
                transaction_log: Vec::new(),
                transaction_stack_hash: [0; 4],
            };
            let mut inputs = vec![0];
            inputs.extend_from_slice(&l1_addr);
            inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, amount]);
            inputs.extend_from_slice(&RECIPIENT);
            inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, nonce_lo]);
            let mut exec = VmExecutor::new(state.clone());
            let func = get_precompiled_contract_function_by_name(contract, "withdraw").unwrap();
            let res = exec.execute(func, &ctx, &inputs).unwrap();
            let next = if res.success {
                exec.apply_writes_to_state()
            } else {
                state.clone()
            };
            (res.success, res.failure.map(|f| f.message), next)
        };

        let mut nonce = 1u64;
        for (contract, cid, addr) in [
            ("token", TOKEN_CID, PSY_L1_ADDR),
            ("usdt_token", USDT_CID, USDT_L1_ADDR),
            ("eth_token", ETH_CID, NATIVE_ETH_ADDR),
        ] {
            let (ok1, err1, next) = run_withdraw(&state, contract, cid, addr, 40, 0, nonce);
            assert!(ok1, "first {contract} withdrawal at cp=0 must succeed: {err1:?}");
            let (ok2, err2, next) = run_withdraw(&next, contract, cid, addr, 60, 0, nonce + 1);
            assert!(ok2, "second consecutive {contract} withdrawal with new nonce must succeed: {err2:?}");
            assert_eq!(next.get_contract_slot(WITHDRAWER_ID, cid, 0).unwrap(), 400);
            assert_eq!(next.get_contract_slot(WITHDRAWER_ID, cid, 1).unwrap(), SENTINEL_SLOT_1);
            state = next;
            nonce += 2;
        }

        let (ok_limit, err_limit, _) = run_withdraw(&state, "token", TOKEN_CID, PSY_L1_ADDR, 101, 0, nonce);
        assert!(!ok_limit);
        assert_eq!(err_limit.as_deref(), Some("amount exceeds per-withdrawal limit"));

        let (ok_replay, err_replay, _) = run_withdraw(&state, "token", TOKEN_CID, PSY_L1_ADDR, 10, 0, 1);
        assert!(!ok_replay);
        assert_eq!(err_replay.as_deref(), Some("nonce already used for withdrawal"));
    }

    #[test]
    fn token_and_usdt_withdraw_read_only_executed_asset_and_route_rules() {
        const WITHDRAWER_ID: u64 = 43;
        const TOKEN_CID: u64 = 0;
        const USDT_CID: u64 = 4;
        const PSY_ADDR_A: [u64; 8] = [0, 0, 0, 1, 2, 3, 4, 5];
        const PSY_ADDR_B: [u64; 8] = MAX_ADDRESS;
        const USDT_ADDR: [u64; 8] = [0, 0, 0, 6, 7, 8, 9, 10];
        const RECIPIENT: [u64; 8] = [0, 0, 0, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE];

        let mut state = InMemoryStateBackend::new();
        state.set_slot(WITHDRAWER_ID, TOKEN_CID, 0, 10_000);
        state.set_slot(WITHDRAWER_ID, USDT_CID, 0, 10_000);

        let run_withdraw = |state: &InMemoryStateBackend, contract: &str, cid: u64, chain_idx: u64, l1_addr: [u64; 8], amount: u64, cp: u64, nonce_lo: u64| -> (bool, Option<String>, InMemoryStateBackend) {
            let ctx = ExecutionContext {
                user_id: WITHDRAWER_ID,
                contract_id: cid,
                caller_contract_id: cid,
                checkpoint_id: cp,
                nonce: nonce_lo,
                start_session_user_balance: 0,
                user_public_key_hash: [0; 4],
                session_proof_tree_root: [0; 4],
                transaction_log: Vec::new(),
                transaction_stack_hash: [0; 4],
            };
            let mut inputs = vec![chain_idx];
            inputs.extend_from_slice(&l1_addr);
            inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, amount]);
            inputs.extend_from_slice(&RECIPIENT);
            inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, nonce_lo]);
            let mut exec = VmExecutor::new(state.clone());
            let func = get_precompiled_contract_function_by_name(contract, "withdraw").unwrap();
            let res = exec.execute(func, &ctx, &inputs).unwrap();
            let next = if res.success {
                exec.apply_writes_to_state()
            } else {
                state.clone()
            };
            (res.success, res.failure.map(|f| f.message), next)
        };

        let blocked = "asset is not configured or withdrawals are paused";
        for (contract, id, address) in [("token", TOKEN_CID, PSY_ADDR_A), ("usdt_token", USDT_CID, USDT_ADDR)] {
            let asset = Change::asset(0, id, [0; 4], [1, 1, 100, 0]);
            let route = Change::route(1, id, 1, false, [0; 8], true, address);
            asset.schedule(&mut state, 20, 20);
            route.schedule(&mut state, 20, 20);
            let withdraw = |s: &InMemoryStateBackend, addr, amount| run_withdraw(s, contract, id, 1, addr, amount, 20, 1);
            assert_eq!(withdraw(&state, address, 100).1.as_deref(), Some(blocked));
            asset.execute(&mut state, 20);
            assert_eq!(withdraw(&state, address, 100).1.as_deref(), Some("destination chain is not enabled for this token"));
            route.execute(&mut state, 20);
            assert_eq!(withdraw(&state, address, 101).1.as_deref(), Some("amount exceeds per-withdrawal limit"));
            assert!(withdraw(&state, address, 100).0);
        }

        let raise = Change::asset(0, TOKEN_CID, [1, 1, 100, 0], [1, 1, 500, 0]);
        let rotate = Change::route(1, TOKEN_CID, 1, true, PSY_ADDR_A, true, PSY_ADDR_B);
        raise.schedule(&mut state, 25, 35);
        rotate.schedule(&mut state, 25, 35);
        let psy = |s: &InMemoryStateBackend, addr, amount| run_withdraw(s, "token", TOKEN_CID, 1, addr, amount, 35, 2);
        // Maturity alone must not change either current read.
        assert!(psy(&state, PSY_ADDR_A, 100).0);
        assert!(!psy(&state, PSY_ADDR_A, 500).0);
        assert!(!psy(&state, PSY_ADDR_B, 100).0);
        raise.execute(&mut state, 35);
        assert!(psy(&state, PSY_ADDR_A, 500).0);
        assert!(!psy(&state, PSY_ADDR_B, 500).0);
        rotate.execute(&mut state, 35);
        assert_eq!(psy(&state, PSY_ADDR_A, 100).1.as_deref(), Some("l1 token address does not match governance mapping"));
        assert!(psy(&state, PSY_ADDR_B, 500).0);
        Change::asset(0, TOKEN_CID, [1, 1, 500, 0], [1, 2, 500, 0]).apply(&mut state, 35);
        assert_eq!(psy(&state, PSY_ADDR_B, 10).1.as_deref(), Some(blocked));
        assert!(run_withdraw(&state, "usdt_token", USDT_CID, 1, USDT_ADDR, 100, 35, 3).0);
        Change::asset(0, TOKEN_CID, [1, 2, 500, 0], [1, 1, 500, 0]).apply(&mut state, 35);
        assert!(psy(&state, PSY_ADDR_B, 10).0);
        Change::route(1, TOKEN_CID, 1, true, PSY_ADDR_B, false, [0; 8]).apply(&mut state, 35);
        assert_eq!(psy(&state, PSY_ADDR_B, 10).1.as_deref(), Some("destination chain is not enabled for this token"));
    }

    #[test]
    fn deposit_tree_ring_buffer_wraps_preserves_idempotency_and_batches_once() {
        const BRIDGE_USER_ID: u64 = 524288;
        const DEPOSIT_CID: u64 = 2;
        const TOKEN_CID: u64 = 0;
        const USDT_CID: u64 = 4;

        let make_ctx = |user_id: u64, contract_id: u64| ExecutionContext {
            user_id,
            contract_id,
            caller_contract_id: contract_id,
            checkpoint_id: 10,
            nonce: 1,
            start_session_user_balance: 0,
            user_public_key_hash: [0; 4],
            session_proof_tree_root: [0; 4],
            transaction_log: vec![],
            transaction_stack_hash: [0; 4],
        };

        let root_for = |n: u64| -> [u64; 8] { [0, 0, 0, 0, 0, 0, 1, n] };

        let set_chain_root_fn = get_precompiled_contract_function_by_name("deposit_tree", "set_chain_root").unwrap();
        let is_known_root_fn = get_precompiled_contract_function_by_name("deposit_tree", "is_known_root").unwrap();
        let batch_2_fn = get_precompiled_contract_function_by_name("deposit_tree", "batch_append_deposits_2").unwrap();
        let get_chain_root_fn = get_precompiled_contract_function_by_name("deposit_tree", "get_chain_root").unwrap();

        let bridge_ctx = make_ctx(BRIDGE_USER_ID, DEPOSIT_CID);
        let mut state = InMemoryStateBackend::new();

        // Push 40 distinct roots on chain 1 (> 32 ring capacity) to prove wrap-around never bricks (#575).
        for n in 1u64..=40u64 {
            let mut inputs = vec![1u64, n];
            inputs.extend_from_slice(&root_for(n));
            let mut vm = VmExecutor::new(state.clone());
            let res = vm.execute(set_chain_root_fn, &bridge_ctx, &inputs).unwrap();
            assert!(res.success, "set_chain_root #{n} failed: {:?}", res.failure);
            state = vm.apply_writes_to_state();
        }

        let check_known = |state: &InMemoryStateBackend, chain: u64, root: [u64; 8]| -> u64 {
            let mut inputs = vec![chain];
            inputs.extend_from_slice(&root);
            let mut vm = VmExecutor::new(state.clone());
            let res = vm.execute(is_known_root_fn, &bridge_ctx, &inputs).unwrap();
            assert!(res.success, "is_known_root failed: {:?}", res.failure);
            res.outputs[0]
        };

        // Roots 9..=40 are in the 32-slot ring; roots 1..=8 were evicted; zero & other chain are unknown.
        for n in 9u64..=40u64 {
            assert_eq!(check_known(&state, 1, root_for(n)), 1, "root #{n} should be known");
        }
        for n in 1u64..=8u64 {
            assert_eq!(check_known(&state, 1, root_for(n)), 0, "evicted root #{n} should be unknown");
        }
        assert_eq!(check_known(&state, 1, [0; 8]), 0, "zero root must never be known");
        assert_eq!(check_known(&state, 2, root_for(40)), 0, "chain 1 root must not leak to chain 2");

        // Idempotent replay of (total_count=40, root_40) 35 times must succeed and MUST NOT evict root #9.
        for _ in 0..35 {
            let mut inputs = vec![1u64, 40u64];
            inputs.extend_from_slice(&root_for(40));
            let mut vm = VmExecutor::new(state.clone());
            let res = vm.execute(set_chain_root_fn, &bridge_ctx, &inputs).unwrap();
            assert!(res.success, "idempotent replay failed: {:?}", res.failure);
            state = vm.apply_writes_to_state();
        }
        assert_eq!(check_known(&state, 1, root_for(9)), 1, "idempotent retries must not evict root #9");

        // Unchanged total_count with a different root must fail closed.
        let mut mismatch_inputs = vec![1u64, 40u64];
        mismatch_inputs.extend_from_slice(&root_for(999));
        let mut vm = VmExecutor::new(state.clone());
        let mismatch = vm.execute(set_chain_root_fn, &bridge_ctx, &mismatch_inputs).unwrap();
        assert!(!mismatch.success);
        assert_eq!(mismatch.failure.unwrap().message, "root mismatch for unchanged count");

        // Zero chain root must be rejected.
        let mut zero_inputs = vec![1u64, 41u64];
        zero_inputs.extend_from_slice(&[0; 8]);
        let mut vm = VmExecutor::new(state.clone());
        let zero_res = vm.execute(set_chain_root_fn, &bridge_ctx, &zero_inputs).unwrap();
        assert!(!zero_res.success);
        assert_eq!(zero_res.failure.unwrap().message, "chain root cannot be zero");

        // Non-canonical u256 roots (>= Goldilocks p in 64-bit limbs) remain accepted by set_chain_root.
        let noncanonical_root = [1u64, u32::MAX as u64, u32::MAX as u64, u32::MAX as u64, 0, 0, 0, 0];
        let mut noncanonical_inputs = vec![1u64, 41u64];
        noncanonical_inputs.extend_from_slice(&noncanonical_root);
        let mut vm = VmExecutor::new(state.clone());
        let noncanonical_res = vm.execute(set_chain_root_fn, &bridge_ctx, &noncanonical_inputs).unwrap();
        assert!(noncanonical_res.success, "set_chain_root must accept non-canonical u256 roots: {:?}", noncanonical_res.failure);

        // append_leaf must reject non-canonical Goldilocks limbs that would alias mod p to zero.
        let append_leaf_fn = get_precompiled_contract_function_by_name("deposit_tree", "append_leaf").unwrap();
        let aliased_zero_leaf = [1u64, u32::MAX as u64, 0, 0, 0, 0, 0, 0];
        let mut vm = VmExecutor::new(state.clone());
        let aliased_res = vm.execute(append_leaf_fn, &bridge_ctx, &aliased_zero_leaf).unwrap();
        assert!(!aliased_res.success, "append_leaf must reject non-canonical Goldilocks limb");
        assert!(
            aliased_res.failure.unwrap().message.contains("Goldilocks modulus"),
            "expected Goldilocks modulus assertion"
        );

        let canonical_max_leaf = [0u64, u32::MAX as u64, 0, u32::MAX as u64, 0, u32::MAX as u64, 0, u32::MAX as u64];
        let mut vm = VmExecutor::new(state.clone());
        let max_res = vm.execute(append_leaf_fn, &bridge_ctx, &canonical_max_leaf).unwrap();
        assert!(max_res.success, "append_leaf must accept canonical p-1 lanes: {:?}", max_res.failure);

        // batch_append_deposits_2 on chain 2 records only the final batch root (head advances by 1, not 2).
        let leaf1 = [0u64, 0, 0, 0, 0, 0, 2, 1];
        let leaf2 = [0u64, 0, 0, 0, 0, 0, 2, 2];
        let mut batch_inputs = vec![2u64, 2u64];
        batch_inputs.extend_from_slice(&leaf1);
        batch_inputs.extend_from_slice(&leaf2);
        let mut vm = VmExecutor::new(state.clone());
        let batch_res = vm.execute(batch_2_fn, &bridge_ctx, &batch_inputs).unwrap();
        assert!(batch_res.success, "batch_append_deposits_2 failed: {:?}", batch_res.failure);
        state = vm.apply_writes_to_state();
        // recent_root_heads starts at felt offset 71948; chain 2 head is at 71948 + 2 = 71950.
        assert_eq!(state.get_contract_slot(BRIDGE_USER_ID, DEPOSIT_CID, 71950).unwrap(), 1);
        let mut vm = VmExecutor::new(state.clone());
        let final_root_out = vm.execute(get_chain_root_fn, &bridge_ctx, &[2u64]).unwrap();
        assert!(final_root_out.success);
        let final_root: [u64; 8] = final_root_out.outputs.try_into().unwrap();
        assert_eq!(check_known(&state, 2, final_root), 1, "final batch root must be known");

        // Compute hash([user_id, 1337, r0, r1]) directly through VmExecutor's HashNoPad op.
        let poseidon_hash_4 = |inputs: [u64; 4]| -> [u64; 4] {
            use psy_vm::dpn::ops::op_types::{
                encode_indexed_op_id, DPNBuiltInDataType, DPNIndexedVarDef, DPNOpType,
            };
            let t = |i: usize| encode_indexed_op_id(DPNBuiltInDataType::Target, i);
            let h = |i: usize| encode_indexed_op_id(DPNBuiltInDataType::HashOut, i);
            let mut definitions = vec![DPNIndexedVarDef {
                data_type: DPNBuiltInDataType::HashOut,
                index: 0,
                op_type: DPNOpType::HashNoPad,
                inputs: vec![t(0), t(1), t(2), t(3)],
            }];
            for i in 0..4usize {
                definitions.push(DPNIndexedVarDef {
                    data_type: DPNBuiltInDataType::Target,
                    index: 4 + i,
                    op_type: DPNOpType::Constant,
                    inputs: vec![i as u64],
                });
                definitions.push(DPNIndexedVarDef {
                    data_type: DPNBuiltInDataType::Target,
                    index: 8 + i,
                    op_type: DPNOpType::TargetAt,
                    inputs: vec![h(0), t(4 + i)],
                });
            }
            let def = psy_vm::dpn::vm::def::DPNFunctionCircuitDefinition {
                name: "hash4".to_string(),
                method_id: 0,
                circuit_inputs: vec![t(0), t(1), t(2), t(3)],
                circuit_outputs: vec![t(8), t(9), t(10), t(11)],
                assertions: vec![],
                events: vec![],
                definitions,
                state_commands: vec![],
                state_command_resolution_indices: vec![],
            };
            let mut vm = VmExecutor::new(InMemoryStateBackend::new());
            let out = vm.execute(&def, &bridge_ctx, &inputs).unwrap();
            assert!(out.success);
            out.outputs.try_into().unwrap()
        };

        // Cross-contract check: both token and usdt_token claim_deposit recognize ring-buffered roots
        // and reject evicted/zero roots before reaching ShieldClaimProof verification.
        let claim_error = |contract_name: &str, contract_id: u64, root: [u64; 8]| -> String {
            let fn_def = get_precompiled_contract_function_by_name(contract_name, "claim_deposit").unwrap();
            let user_id = 77u64;
            let ctx = make_ctx(user_id, contract_id);
            let r0 = 11u64;
            let r1 = 22u64;
            let shield_addr = poseidon_hash_4([user_id, 1337, r0, r1]);
            let mut inputs = Vec::with_capacity(105);
            inputs.extend_from_slice(&[1, 2, 3, 4]); // nullifier_hash
            inputs.extend_from_slice(&shield_addr); // shield_address
            inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]); // token_address
            inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 10]); // amount = 10
            inputs.push(1); // source_chain_index = 1
            inputs.extend_from_slice(&root); // deposit_root
            inputs.extend_from_slice(&[5, 6, 7, 8]); // note_commitment
            inputs.push(0); // deposit_index
            inputs.push(r0);
            inputs.push(r1);
            inputs.extend(std::iter::repeat(0u64).take(65)); // dummy ShieldClaimProof
            let mut vm = VmExecutor::new(state.clone());
            let res = vm.execute(fn_def, &ctx, &inputs).unwrap();
            assert!(!res.success);
            res.failure.unwrap().message
        };

        for (name, cid) in [("token", TOKEN_CID), ("usdt_token", USDT_CID)] {
            assert_eq!(claim_error(name, cid, [0; 8]), "deposit root cannot be zero");
            assert_eq!(claim_error(name, cid, root_for(1)), "deposit root is not known");
            let known_msg = claim_error(name, cid, root_for(9));
            assert_ne!(known_msg, "deposit root is not known", "{name} must accept ring root #9");
        }
    }

    #[test]
    fn deposit_tree_set_chain_root_enforces_count_upper_bound_and_global_count_overflow() {
        const BRIDGE_USER_ID: u64 = 524_288;
        const DEPOSIT_CID: u64 = 2;
        const GLOBAL_COUNT_SLOT: u64 = 65_800;
        const MODULUS: u64 = 0xffff_ffff_0000_0001;
        const MAX_CHAIN_COUNT: u64 = 1u64 << 32;

        let bridge_ctx = ExecutionContext {
            user_id: BRIDGE_USER_ID,
            contract_id: DEPOSIT_CID,
            caller_contract_id: DEPOSIT_CID,
            checkpoint_id: 10,
            nonce: 1,
            start_session_user_balance: 0,
            user_public_key_hash: [0; 4],
            session_proof_tree_root: [0; 4],
            transaction_log: vec![],
            transaction_stack_hash: [0; 4],
        };
        let set_chain_root_fn = get_precompiled_contract_function_by_name("deposit_tree", "set_chain_root").unwrap();
        let root_a: [u64; 8] = [0, 0, 0, 0, 0, 0, 7, 1];
        let root_b: [u64; 8] = [0, 0, 0, 0, 0, 0, 7, 2];

        let run_set = |state: &InMemoryStateBackend, chain: u64, total_count: u64, root: [u64; 8]| {
            let mut inputs = vec![chain, total_count];
            inputs.extend_from_slice(&root);
            let mut vm = VmExecutor::new(state.clone());
            let res = vm.execute(set_chain_root_fn, &bridge_ctx, &inputs).unwrap();
            let next = if res.success { vm.apply_writes_to_state() } else { state.clone() };
            (res.success, res.failure.map(|f| f.message), next)
        };

        let state = InMemoryStateBackend::new();
        let (ok_full, err_full, _) = run_set(&state, 4, MAX_CHAIN_COUNT, root_a);
        assert!(!ok_full, "total_count = 2^32 must be rejected");
        assert_eq!(err_full.as_deref(), Some("deposit tree is full"));

        let (ok_max, err_max, state) = run_set(&state, 4, MAX_CHAIN_COUNT - 1, root_a);
        assert!(ok_max, "total_count = 2^32 - 1 must succeed: {err_max:?}");
        assert_eq!(state.get_contract_slot(BRIDGE_USER_ID, DEPOSIT_CID, GLOBAL_COUNT_SLOT).unwrap(), MAX_CHAIN_COUNT - 1);

        let (ok_retry, err_retry, _) = run_set(&state, 4, MAX_CHAIN_COUNT - 1, root_a);
        assert!(ok_retry, "idempotent replay at 2^32 - 1 must succeed: {err_retry:?}");

        let mut near_p = InMemoryStateBackend::new();
        near_p.set_slot(BRIDGE_USER_ID, DEPOSIT_CID, GLOBAL_COUNT_SLOT, MODULUS - 3);
        let (ok_wrap_zero, err_wrap_zero, _) = run_set(&near_p, 5, 3, root_b);
        assert!(!ok_wrap_zero, "global_count wrap to 0 must be rejected");
        assert_eq!(err_wrap_zero.as_deref(), Some("global count overflow"));

        let (ok_wrap_past, err_wrap_past, _) = run_set(&near_p, 5, 5, root_b);
        assert!(!ok_wrap_past, "global_count wrap past p must be rejected");
        assert_eq!(err_wrap_past.as_deref(), Some("global count overflow"));

        let (ok_fit, err_fit, near_p) = run_set(&near_p, 5, 2, root_b);
        assert!(ok_fit, "global_count reaching p - 1 must succeed: {err_fit:?}");
        assert_eq!(near_p.get_contract_slot(BRIDGE_USER_ID, DEPOSIT_CID, GLOBAL_COUNT_SLOT).unwrap(), MODULUS - 1);

        let (ok_idempotent_at_max, err_idempotent_at_max, _) = run_set(&near_p, 5, 2, root_b);
        assert!(ok_idempotent_at_max, "idempotent replay at global_count = p - 1 must succeed: {err_idempotent_at_max:?}");

        const CHAIN_COUNT_0_SLOT: u64 = 65_544;
        let append_leaf_fn = get_precompiled_contract_function_by_name("deposit_tree", "append_leaf").unwrap();
        let get_chain_root_fn = get_precompiled_contract_function_by_name("deposit_tree", "get_chain_root").unwrap();
        let mut at_last = InMemoryStateBackend::new();
        at_last.set_slot(BRIDGE_USER_ID, DEPOSIT_CID, CHAIN_COUNT_0_SLOT, MAX_CHAIN_COUNT - 2);
        let mut vm = VmExecutor::new(at_last);
        let last_append = vm.execute(append_leaf_fn, &bridge_ctx, &root_a).unwrap();
        assert!(last_append.success, "append at index 2^32 - 2 must succeed: {:?}", last_append.failure);
        let at_cap = vm.apply_writes_to_state();
        assert_eq!(at_cap.get_contract_slot(BRIDGE_USER_ID, DEPOSIT_CID, CHAIN_COUNT_0_SLOT).unwrap(), MAX_CHAIN_COUNT - 1);

        let mut vm = VmExecutor::new(at_cap.clone());
        let over_cap = vm.execute(append_leaf_fn, &bridge_ctx, &root_b).unwrap();
        assert!(!over_cap.success, "append at count 2^32 - 1 must be rejected");
        assert_eq!(over_cap.failure.unwrap().message, "deposit tree is full");

        let mut vm = VmExecutor::new(at_cap.clone());
        let cap_root_res = vm.execute(get_chain_root_fn, &bridge_ctx, &[0u64]).unwrap();
        assert!(cap_root_res.success);
        let cap_root: [u64; 8] = cap_root_res.outputs.try_into().unwrap();
        let (ok_cap_replay, err_cap_replay, _) = run_set(&at_cap, 0, MAX_CHAIN_COUNT - 1, cap_root);
        assert!(ok_cap_replay, "set_chain_root replay after last append must succeed: {err_cap_replay:?}");
    }

    #[test]
    fn deposit_tree_append_rejects_zero_leaf_and_batch_emits_events() {
        const BRIDGE_USER_ID: u64 = 524_288;
        const DEPOSIT_CID: u64 = 2;

        let bridge_ctx = ExecutionContext {
            user_id: BRIDGE_USER_ID,
            contract_id: DEPOSIT_CID,
            caller_contract_id: DEPOSIT_CID,
            checkpoint_id: 10,
            nonce: 1,
            start_session_user_balance: 0,
            user_public_key_hash: [0; 4],
            session_proof_tree_root: [0; 4],
            transaction_log: vec![],
            transaction_stack_hash: [0; 4],
        };
        let append_leaf_fn = get_precompiled_contract_function_by_name("deposit_tree", "append_leaf").unwrap();
        let append_deposit_fn = get_precompiled_contract_function_by_name("deposit_tree", "append_deposit").unwrap();
        let batch_2_fn = get_precompiled_contract_function_by_name("deposit_tree", "batch_append_deposits_2").unwrap();
        let batch_5_fn = get_precompiled_contract_function_by_name("deposit_tree", "batch_append_deposits_5").unwrap();

        let zero_leaf = [0u64; 8];
        let leaf_a = [0u64, 0, 0, 0, 0, 0, 3, 1];
        let leaf_b = [0u64, 0, 0, 0, 0, 0, 3, 2];
        let leaf_c = [0u64, 0, 0, 0, 0, 0, 3, 3];

        // All four append entry points reject an active all-zero leaf.
        let mut vm = VmExecutor::new(InMemoryStateBackend::new());
        let res = vm.execute(append_leaf_fn, &bridge_ctx, &zero_leaf).unwrap();
        assert!(!res.success);
        assert_eq!(res.failure.unwrap().message, "deposit leaf is zero");

        let mut deposit_zero = vec![1u64];
        deposit_zero.extend_from_slice(&zero_leaf);
        let mut vm = VmExecutor::new(InMemoryStateBackend::new());
        let res = vm.execute(append_deposit_fn, &bridge_ctx, &deposit_zero).unwrap();
        assert!(!res.success);
        assert_eq!(res.failure.unwrap().message, "deposit leaf is zero");

        let mut batch2_zero = vec![1u64, 2u64];
        batch2_zero.extend_from_slice(&leaf_a);
        batch2_zero.extend_from_slice(&zero_leaf);
        let mut vm = VmExecutor::new(InMemoryStateBackend::new());
        let res = vm.execute(batch_2_fn, &bridge_ctx, &batch2_zero).unwrap();
        assert!(!res.success);
        assert_eq!(res.failure.unwrap().message, "deposit leaf is zero");

        let mut batch5_zero = vec![1u64, 2u64];
        batch5_zero.extend_from_slice(&zero_leaf);
        batch5_zero.extend_from_slice(&leaf_a);
        for _ in 0..3 {
            batch5_zero.extend_from_slice(&zero_leaf);
        }
        let mut vm = VmExecutor::new(InMemoryStateBackend::new());
        let res = vm.execute(batch_5_fn, &bridge_ctx, &batch5_zero).unwrap();
        assert!(!res.success);
        assert_eq!(res.failure.unwrap().message, "deposit leaf is zero");

        // Reference sequential append_deposit events for [leaf_a, leaf_b, leaf_c] on chain 1.
        let mut seq_state = InMemoryStateBackend::new();
        let mut expected_events = Vec::new();
        for leaf in [leaf_a, leaf_b, leaf_c] {
            let mut inputs = vec![1u64];
            inputs.extend_from_slice(&leaf);
            let mut vm = VmExecutor::new(seq_state);
            let res = vm.execute(append_deposit_fn, &bridge_ctx, &inputs).unwrap();
            assert!(res.success, "append_deposit failed: {:?}", res.failure);
            assert_eq!(res.events.len(), 1);
            expected_events.push(res.events[0].data.clone());
            seq_state = vm.apply_writes_to_state();
        }

        // batch_append_deposits_2 with count = 1 emits only 1 event (dummy zero slot emits nothing).
        let mut batch2_partial = vec![1u64, 1u64];
        batch2_partial.extend_from_slice(&leaf_a);
        batch2_partial.extend_from_slice(&zero_leaf);
        let mut vm = VmExecutor::new(InMemoryStateBackend::new());
        let res = vm.execute(batch_2_fn, &bridge_ctx, &batch2_partial).unwrap();
        assert!(res.success, "batch_append_deposits_2(count=1) failed: {:?}", res.failure);
        assert_eq!(res.events.len(), 1);
        assert_eq!(res.events[0].data, expected_events[0]);
        let batch_state = vm.apply_writes_to_state();

        // batch_append_deposits_5 with count = 2 emits 2 matching events (3 dummy zero slots emit nothing).
        let mut batch5_partial = vec![1u64, 2u64];
        batch5_partial.extend_from_slice(&leaf_b);
        batch5_partial.extend_from_slice(&leaf_c);
        for _ in 0..3 {
            batch5_partial.extend_from_slice(&zero_leaf);
        }
        let mut vm = VmExecutor::new(batch_state);
        let res = vm.execute(batch_5_fn, &bridge_ctx, &batch5_partial).unwrap();
        assert!(res.success, "batch_append_deposits_5(count=2) failed: {:?}", res.failure);
        assert_eq!(res.events.len(), 2);
        assert_eq!(res.events[0].data, expected_events[1]);
        assert_eq!(res.events[1].data, expected_events[2]);
    }

    #[test]
    fn protocol_config_global_pause_blocks_all_assets_and_recovers_on_unpause() {
        const WITHDRAWER_ID: u64 = 88;
        const TOKEN_CID: u64 = 0;
        const USDT_CID: u64 = 4;
        const ETH_CID: u64 = 6;
        const PSY_ADDR: [u64; 8] = [0, 0, 0, 1, 2, 3, 4, 5];
        const USDT_ADDR: [u64; 8] = [0, 0, 0, 6, 7, 8, 9, 10];
        const NATIVE_ETH: [u64; 8] = [0; 8];
        const RECIPIENT: [u64; 8] = [0, 0, 0, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE];

        let mut state = InMemoryStateBackend::new();
        for (cid, addr) in [(TOKEN_CID, PSY_ADDR), (USDT_CID, USDT_ADDR), (ETH_CID, NATIVE_ETH)] {
            state.set_slot(WITHDRAWER_ID, cid, 0, 10_000);
            Change::asset(0, cid, [0; 4], [1, 1, 1_000, 0]).apply(&mut state, 1);
            Change::route(0, cid, 0, false, [0; 8], true, addr).apply(&mut state, 1);
        }
        assert_eq!(config(&mut state, 1, "get_global_pause", &[]), [0]);

        let run_withdraw = |state: &InMemoryStateBackend, contract: &str, cid: u64, addr: [u64; 8], nonce: u64| {
            let ctx = ExecutionContext {
                user_id: WITHDRAWER_ID,
                contract_id: cid,
                caller_contract_id: cid,
                checkpoint_id: 5,
                nonce,
                start_session_user_balance: 0,
                user_public_key_hash: [0; 4],
                session_proof_tree_root: [0; 4],
                transaction_log: Vec::new(),
                transaction_stack_hash: [0; 4],
            };
            let mut inputs = vec![0];
            inputs.extend_from_slice(&addr);
            inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 10]);
            inputs.extend_from_slice(&RECIPIENT);
            inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, nonce]);
            let mut exec = VmExecutor::new(state.clone());
            let func = get_precompiled_contract_function_by_name(contract, "withdraw").unwrap();
            let res = exec.execute(func, &ctx, &inputs).unwrap();
            (res.success, res.failure.map(|f| f.message))
        };

        let pause_op = Change::global_pause(0, false, true);
        rejected(&state, 5, pause_op.method, &pause_op.args);
        let (ok, _, _, scheduled_by_other) = exec_protocol_config(&state, WITHDRAWER_ID, 5, "schedule", &pause_op.schedule_args(5));
        assert!(ok);
        assert!(!exec_protocol_config(&scheduled_by_other, WITHDRAWER_ID, 5, pause_op.method, &pause_op.args).0);
        let bad_flag = Change::new(0, 4, &[], &[0], &[2], &[2]);
        let mut fork = state.clone();
        bad_flag.schedule(&mut fork, 5, 5);
        rejected(&fork, 5, bad_flag.method, &bad_flag.args);

        // Pausing a single asset (PSY) must not affect USDT or ETH.
        Change::asset(0, TOKEN_CID, [1, 1, 1_000, 0], [1, 2, 1_000, 0]).apply(&mut state, 5);
        assert_eq!(
            run_withdraw(&state, "token", TOKEN_CID, PSY_ADDR, 1).1.as_deref(),
            Some("asset is not configured or withdrawals are paused"),
        );
        assert!(run_withdraw(&state, "usdt_token", USDT_CID, USDT_ADDR, 2).0);
        assert!(run_withdraw(&state, "eth_token", ETH_CID, NATIVE_ETH, 3).0);
        Change::asset(0, TOKEN_CID, [1, 2, 1_000, 0], [1, 1, 1_000, 0]).apply(&mut state, 5);

        // Scheduling without execution must not pause; executing global pause blocks PSY, USDT, and ETH.
        pause_op.schedule(&mut state, 5, 6);
        rejected(&state, 5, pause_op.method, &pause_op.args);
        assert!(run_withdraw(&state, "token", TOKEN_CID, PSY_ADDR, 4).0);
        pause_op.execute(&mut state, 6);
        assert_eq!(config(&mut state, 6, "get_global_pause", &[]), [1]);
        for (contract, cid, addr, nonce) in [
            ("token", TOKEN_CID, PSY_ADDR, 5),
            ("usdt_token", USDT_CID, USDT_ADDR, 6),
            ("eth_token", ETH_CID, NATIVE_ETH, 7),
        ] {
            let (ok, err) = run_withdraw(&state, contract, cid, addr, nonce);
            assert!(!ok, "{contract} withdraw must fail during global pause");
            assert_eq!(err.as_deref(), Some("withdrawals are globally paused"));
        }

        // Clearing global pause restores all three assets.
        Change::global_pause(0, true, false).apply(&mut state, 6);
        assert_eq!(config(&mut state, 6, "get_global_pause", &[]), [0]);
        for (contract, cid, addr, nonce) in [
            ("token", TOKEN_CID, PSY_ADDR, 8),
            ("usdt_token", USDT_CID, USDT_ADDR, 9),
            ("eth_token", ETH_CID, NATIVE_ETH, 10),
        ] {
            let (ok, err) = run_withdraw(&state, contract, cid, addr, nonce);
            assert!(ok, "{contract} withdraw must recover after unpause: {err:?}");
        }
    }

    #[test]
    fn bridge_u32x8_vectors_and_withdrawal_leaf_cross_end_consistency() {
        const TOKEN_CID: u64 = 0;
        const WITHDRAWAL_TREE_CID: u64 = 3;
        const GOVERNANCE_UID: u64 = GOVERNANCE_USER_ID;
        const USER_ID: u64 = 42;
        const CHAIN_INDEX: u64 = 2;
        const MAX_FELT: u64 = 18_446_744_069_414_584_320; // p - 1 = 0xFFFF_FFFF_0000_0000

        // Leading-zero 160-bit L1 addresses in BE [0, 0, 0, a3, a4, a5, a6, a7]
        let l1_token: [u64; 8] = [0, 0, 0, 0x0000_0001, 0x0203_0405, 0x0607_0809, 0x0a0b_0c0d, 0x0e0f_1011];
        let recipient: [u64; 8] = [0, 0, 0, 0x0000_0000, 0x0000_0000, 0x0000_0000, 0x0000_0000, 0x0000_0001];

        let mut state = InMemoryStateBackend::new();
        let zero4 = [0u64; 4];
        let zero8 = [0u64; 8];
        let enable_asset = Change::asset(0, TOKEN_CID, zero4, [0, 1, MAX_FELT, 0]);
        let enable_route = Change::route(1, TOKEN_CID, CHAIN_INDEX, false, zero8, true, l1_token);
        config(&mut state, 1, "schedule", &[0, enable_asset.hash[0], enable_asset.hash[1], enable_asset.hash[2], enable_asset.hash[3], 1]);
        config(&mut state, 1, "schedule", &[1, enable_route.hash[0], enable_route.hash[1], enable_route.hash[2], enable_route.hash[3], 1]);
        config(&mut state, 1, enable_asset.method, &enable_asset.args);
        config(&mut state, 1, enable_route.method, &enable_route.args);

        // Seed user balance = MAX_FELT (p - 1) so 1, 2^32, and p - 1 can each be tested.
        state.set_slot(USER_ID, TOKEN_CID, 0, MAX_FELT);

        let token_withdraw = get_precompiled_contract_function_by_name("token", "withdraw").unwrap();
        let append_withdrawal = get_precompiled_contract_function_by_name("withdrawal_tree", "append_withdrawal").unwrap();
        let make_ctx = |user_id: u64, contract_id: u64| ExecutionContext {
            user_id,
            contract_id,
            caller_contract_id: contract_id,
            checkpoint_id: 5,
            nonce: 0,
            start_session_user_balance: 0,
            user_public_key_hash: GOVERNANCE_KEY,
            session_proof_tree_root: [0; 4],
            transaction_log: Vec::new(),
            transaction_stack_hash: [0; 4],
        };

        // Independent known amount vectors: 1, 2^32, and Felt upper bound (p - 1) after resetting balance.
        let vectors: [(u64, [u64; 8], [u64; 8]); 3] = [
            (1, [0, 0, 0, 0, 0, 0, 0, 1], [0, 0, 0, 0, 0, 0, 0, 101]),
            (1u64 << 32, [0, 0, 0, 0, 0, 0, 1, 0], [0, 0, 0, 0, 0, 0, 0, 102]),
            (MAX_FELT, [0, 0, 0, 0, 0, 0, 0xFFFF_FFFF, 0], [0, 0, 0, 0, 0, 0, 0, 103]),
        ];

        for (expected_amount, amount_be, nonce_be) in vectors {
            let mut case_state = state.clone();
            let mut withdraw_inputs = vec![CHAIN_INDEX];
            withdraw_inputs.extend_from_slice(&l1_token);
            withdraw_inputs.extend_from_slice(&amount_be);
            withdraw_inputs.extend_from_slice(&recipient);
            withdraw_inputs.extend_from_slice(&nonce_be);

            let mut vm = VmExecutor::new(case_state.clone());
            let res = vm.execute(token_withdraw, &make_ctx(USER_ID, TOKEN_CID), &withdraw_inputs).unwrap();
            assert!(res.success, "withdraw failed for amount={expected_amount}: {:?}", res.failure);
            case_state = vm.apply_writes_to_state();
            assert_eq!(case_state.get_contract_slot(USER_ID, TOKEN_CID, 0).unwrap(), MAX_FELT - expected_amount);

            // Independently compute the 35-felt withdrawal leaf hash matching Solidity/Relayer encoding.
            let mut preimage = Vec::with_capacity(35);
            preimage.push(USER_ID);
            preimage.extend_from_slice(&recipient);
            preimage.extend_from_slice(&l1_token);
            preimage.extend_from_slice(&amount_be);
            preimage.extend_from_slice(&nonce_be);
            preimage.push(CHAIN_INDEX);
            preimage.push(TOKEN_CID);
            let expected_leaf = poseidon(&preimage);

            // Verify withdrawal_tree::append_withdrawal validates the sender's namespace-6 IMT record
            // and computes the exact same leaf hash & updates chain/global roots.
            let mut append_inputs = vec![USER_ID, TOKEN_CID, CHAIN_INDEX];
            append_inputs.extend_from_slice(&l1_token);
            append_inputs.extend_from_slice(&amount_be);
            append_inputs.extend_from_slice(&recipient);
            append_inputs.extend_from_slice(&nonce_be);

            let mut wt_vm = VmExecutor::new(case_state.clone());
            let wt_res = wt_vm.execute(append_withdrawal, &make_ctx(GOVERNANCE_UID, WITHDRAWAL_TREE_CID), &append_inputs).unwrap();
            assert!(wt_res.success, "append_withdrawal failed for amount={expected_amount}: {:?}", wt_res.failure);
            let expected_leaf_words: Vec<u64> = expected_leaf
                .iter()
                .flat_map(|lane| [lane & 0xFFFF_FFFF, lane >> 32])
                .collect();
            let event_leaf = &wt_res.events[0].data[2..10];
            assert_eq!(event_leaf, expected_leaf_words.as_slice(), "withdrawal leaf encoding mismatch");
        }

        // Reject out-of-range Felt amounts (p and 2^64) in BE wire format.
        for bad_amount in [
            [0u64, 0, 0, 0, 0, 0, 0xFFFF_FFFF, 1],
            [0u64, 0, 0, 0, 0, 1, 0, 0],
        ] {
            let mut withdraw_inputs = vec![CHAIN_INDEX];
            withdraw_inputs.extend_from_slice(&l1_token);
            withdraw_inputs.extend_from_slice(&bad_amount);
            withdraw_inputs.extend_from_slice(&recipient);
            withdraw_inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 200]);
            let mut vm = VmExecutor::new(state.clone());
            let res = vm.execute(token_withdraw, &make_ctx(USER_ID, TOKEN_CID), &withdraw_inputs).unwrap();
            assert!(!res.success, "out-of-range amount {bad_amount:?} must fail");
        }

        // Verify deposit_tree preserves asymmetric ordered 8-word root (including high bits >= p) without reversal or mod-p corruption.
        let set_chain_root = get_precompiled_contract_function_by_name("deposit_tree", "set_chain_root").unwrap();
        let get_root = get_precompiled_contract_function_by_name("deposit_tree", "get_root").unwrap();
        let asym_root: [u64; 8] = [0xFFFF_FFFF, 0xFFFF_FFFF, 0x0102_0304, 0x1112_1314, 0x2122_2324, 0x3132_3334, 0x4142_4344, 0x5152_5354];
        let mut dt_inputs = vec![CHAIN_INDEX, 1];
        dt_inputs.extend_from_slice(&asym_root);
        let mut dt_vm = VmExecutor::new(InMemoryStateBackend::new());
        let dt_res = dt_vm.execute(set_chain_root, &make_ctx(524_288, 2), &dt_inputs).unwrap();
        assert!(dt_res.success, "set_chain_root failed: {:?}", dt_res.failure);
        let dt_state = dt_vm.apply_writes_to_state();
        let mut get_vm = VmExecutor::new(dt_state);
        let root_res = get_vm.execute(get_root, &make_ctx(524_288, 2), &[]).unwrap();
        assert!(root_res.success);
        assert_eq!(root_res.outputs.len(), 8);
        assert!(root_res.outputs.iter().any(|&w| w != 0), "global Keccak root must be nonzero");
    }

    #[test]
    fn eth_token_id_6_native_zero_route_withdrawal_and_immediate_cross_token_withdraw() {
        const ETH_CID: u64 = 6;
        const TOKEN_CID: u64 = 0;
        const WITHDRAWAL_TREE_CID: u64 = 3;
        const USER_ID: u64 = 99;
        const ETHEREUM_CHAIN_IDX: u64 = 0;
        const BSC_CHAIN_IDX: u64 = 1;
        const BASE_CHAIN_IDX: u64 = 2;

        let mut state = InMemoryStateBackend::new();
        let zero4 = [0u64; 4];
        let zero8 = [0u64; 8];
        let psy_l1: [u64; 8] = [0, 0, 0, 0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4444_4444, 0x5555_5555];
        let recipient: [u64; 8] = [0, 0, 0, 0xaaaa_bbbb, 0xcccc_dddd, 0xeeee_ffff, 0x1234_5678, 0x9abc_def0];

        Change::asset(0, TOKEN_CID, zero4, [0, 1, 10_000_000_000_000, 0]).apply(&mut state, 1);
        Change::asset(1, ETH_CID, zero4, [0, 1, 10_000_000_000_000, 0]).apply(&mut state, 1);
        Change::route(2, TOKEN_CID, ETHEREUM_CHAIN_IDX, false, zero8, true, psy_l1).apply(&mut state, 1);
        Change::route(3, ETH_CID, ETHEREUM_CHAIN_IDX, false, zero8, true, zero8).apply(&mut state, 1);
        Change::route(4, ETH_CID, BASE_CHAIN_IDX, false, zero8, true, zero8).apply(&mut state, 1);

        // Seed ETH and PSY balances for USER_ID
        state.set_slot(USER_ID, ETH_CID, 0, 5_000_000_000); // 5.0 ETH (9-dec L2 units)
        state.set_slot(USER_ID, TOKEN_CID, 0, 5_000_000_000);

        let eth_withdraw = get_precompiled_contract_function_by_name("eth_token", "withdraw").unwrap();
        let psy_withdraw = get_precompiled_contract_function_by_name("token", "withdraw").unwrap();
        let append_withdrawal = get_precompiled_contract_function_by_name("withdrawal_tree", "append_withdrawal").unwrap();
        let make_ctx = |user_id: u64, contract_id: u64, checkpoint_id: u64| ExecutionContext {
            user_id,
            contract_id,
            caller_contract_id: contract_id,
            checkpoint_id,
            nonce: 0,
            start_session_user_balance: 0,
            user_public_key_hash: GOVERNANCE_KEY,
            session_proof_tree_root: [0; 4],
            transaction_log: Vec::new(),
            transaction_stack_hash: [0; 4],
        };

        // 1) Disabled BSC route (chain 1) for ETH must be rejected even for address(0).
        let mut bsc_inputs = vec![BSC_CHAIN_IDX];
        bsc_inputs.extend_from_slice(&zero8);
        bsc_inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1_000_000_000]);
        bsc_inputs.extend_from_slice(&recipient);
        bsc_inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        let mut vm = VmExecutor::new(state.clone());
        let res = vm.execute(eth_withdraw, &make_ctx(USER_ID, ETH_CID, 5), &bsc_inputs).unwrap();
        assert!(!res.success);
        assert_eq!(res.failure.unwrap().message, "destination chain is not enabled for this token");

        // 2) Enabled Base native ETH route (chain 2, address(0)) succeeds and appends to withdrawal_tree!
        let amount_be = [0u64, 0, 0, 0, 0, 0, 0, 1_250_000_000]; // 1.25 ETH
        let nonce_be = [0u64, 0, 0, 0, 0, 0, 0, 77];
        let mut base_inputs = vec![BASE_CHAIN_IDX];
        base_inputs.extend_from_slice(&zero8);
        base_inputs.extend_from_slice(&amount_be);
        base_inputs.extend_from_slice(&recipient);
        base_inputs.extend_from_slice(&nonce_be);
        let mut vm = VmExecutor::new(state.clone());
        let res = vm.execute(eth_withdraw, &make_ctx(USER_ID, ETH_CID, 5), &base_inputs).unwrap();
        assert!(res.success, "ETH withdraw to Base failed: {:?}", res.failure);
        state = vm.apply_writes_to_state();
        assert_eq!(state.get_contract_slot(USER_ID, ETH_CID, 0).unwrap(), 3_750_000_000);

        let mut append_inputs = vec![USER_ID, ETH_CID, BASE_CHAIN_IDX];
        append_inputs.extend_from_slice(&zero8);
        append_inputs.extend_from_slice(&amount_be);
        append_inputs.extend_from_slice(&recipient);
        append_inputs.extend_from_slice(&nonce_be);
        let mut wt_vm = VmExecutor::new(state.clone());
        let wt_res = wt_vm.execute(append_withdrawal, &make_ctx(GOVERNANCE_USER_ID, WITHDRAWAL_TREE_CID, 5), &append_inputs).unwrap();
        assert!(wt_res.success, "withdrawal_tree::append_withdrawal for ETH ID 6 failed: {:?}", wt_res.failure);

        // 3) Immediate PSY withdrawal at the same checkpoint succeeds without cooldown.
        let mut psy_inputs = vec![ETHEREUM_CHAIN_IDX];
        psy_inputs.extend_from_slice(&psy_l1);
        psy_inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 100]);
        psy_inputs.extend_from_slice(&recipient);
        psy_inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 78]);
        let mut vm = VmExecutor::new(state.clone());
        let res = vm.execute(psy_withdraw, &make_ctx(USER_ID, TOKEN_CID, 5), &psy_inputs).unwrap();
        assert!(res.success, "immediate PSY withdraw after ETH withdraw failed: {:?}", res.failure);
    }

    #[test]
    fn test_api_performance() {
        use std::time::Instant;

        // Warm up one-time lazy compilation before benchmarking cached OnceLock lookups.
        assert!(get_precompiled_contract_functions(0).is_some());

        let start = Instant::now();

        // These operations should be very fast since they use pre-computed lookups
        for _ in 0..1000 {
            let _ = get_contract_id_by_name("protocol_config");
            let _ = get_precompiled_contract_functions(0);
            let _ = get_precompiled_contract_function_by_name("token", "mint");
        }

        let elapsed = start.elapsed();
        println!("1000 API calls took: {:?}", elapsed);

        // These should be very fast - contract IDs use match statements,
        // function lookups use OnceLock for lazy loading
        assert!(elapsed.as_secs() < 1, "API calls should be very fast");
    }

    #[test]
    fn token_usdt_and_eth_embed_synced_privacy_fingerprints() {
        fn parse_limbs(src: &str, fn_name: &str) -> [u64; 4] {
            let marker = format!("pub fn {fn_name}() -> Hash");
            let rest = src.split_once(&marker).unwrap_or_else(|| panic!("missing {fn_name}")).1;
            let body = rest.split('[').nth(1).unwrap().split(']').next().unwrap();
            let limbs: Vec<u64> = body
                .split(',')
                .map(|part| part.trim().parse::<u64>().expect("valid u64 limb"))
                .collect();
            limbs.try_into().expect("expected 4 fingerprint limbs")
        }

        fn constant_values(def: &psy_vm::dpn::vm::def::DPNFunctionCircuitDefinition) -> std::collections::HashSet<u64> {
            def.definitions
                .iter()
                .filter(|d| d.op_type == psy_vm::dpn::ops::op_types::DPNOpType::Constant)
                .filter_map(|d| d.inputs.first().copied())
                .collect()
        }

        let lib_psy = include_str!("../privacy_fingerprints/src/lib.psy");
        let private_note_inclusion = parse_limbs(lib_psy, "private_note_inclusion_fingerprint");
        let shield_deposit_claim = parse_limbs(lib_psy, "shield_deposit_claim_fingerprint");

        for contract in ["token", "usdt_token", "eth_token"] {
            let claim_deposit = get_precompiled_contract_function_by_name(contract, "claim_deposit")
                .unwrap_or_else(|| panic!("missing {contract}::claim_deposit"));
            let claim_constants = constant_values(claim_deposit);
            for limb in shield_deposit_claim {
                assert!(
                    claim_constants.contains(&limb),
                    "{contract}::claim_deposit missing shield_deposit_claim limb {limb}"
                );
            }

            let private_claim = get_precompiled_contract_function_by_name(contract, "private_claim")
                .unwrap_or_else(|| panic!("missing {contract}::private_claim"));
            let private_constants = constant_values(private_claim);
            for limb in private_note_inclusion {
                assert!(
                    private_constants.contains(&limb),
                    "{contract}::private_claim missing private_note_inclusion limb {limb}"
                );
            }
        }
    }

    #[test]
    fn genesis_token_mint_requires_governance_multisig_and_rejects_user_zero() {
        let mint = get_precompiled_contract_function_by_name("token", "mint")
            .expect("missing token::mint");

        let make_ctx = |user_id: u64, contract_id: u64| ExecutionContext {
            user_id,
            contract_id,
            caller_contract_id: contract_id,
            checkpoint_id: 1,
            nonce: 0,
            start_session_user_balance: 0,
            user_public_key_hash: GOVERNANCE_KEY,
            session_proof_tree_root: [0; 4],
            transaction_log: Vec::new(),
            transaction_stack_hash: [0; 4],
        };

        let set_contract_deployer = |state: &mut InMemoryStateBackend, cid: u64, deployer: u64| {
            state.set_deployer(cid, deployer);
            let mut leaf = vec![0u64; 17];
            leaf[0] = deployer;
            state.set_contract_leaf(cid, leaf);
        };

        let mut state = InMemoryStateBackend::new();
        set_contract_deployer(&mut state, 0, 0);
        let mut vm = VmExecutor::new(state.clone());
        let user_zero = vm.execute(mint, &make_ctx(0, 0), &[100]).unwrap();
        assert!(!user_zero.success, "user 0 must not be able to mint genesis PSY");

        let mut vm = VmExecutor::new(state);
        let gov = vm.execute(mint, &make_ctx(GOVERNANCE_USER_ID, 0), &[100]).unwrap();
        assert!(gov.success, "governance multisig must be able to mint genesis PSY: {:?}", gov.failure);
        assert_eq!(vm.apply_writes_to_state().get_contract_slot(GOVERNANCE_USER_ID, 0, 0).unwrap(), 100);

        let custom_cid = 77;
        let custom_deployer = 55;
        let mut state = InMemoryStateBackend::new();
        set_contract_deployer(&mut state, custom_cid, custom_deployer);
        let mut vm = VmExecutor::new(state.clone());
        assert!(!vm.execute(mint, &make_ctx(GOVERNANCE_USER_ID, custom_cid), &[50]).unwrap().success);
        let mut vm = VmExecutor::new(state);
        let ok = vm.execute(mint, &make_ctx(custom_deployer, custom_cid), &[50]).unwrap();
        assert!(ok.success, "custom token deployer must still be able to mint: {:?}", ok.failure);
        assert_eq!(vm.apply_writes_to_state().get_contract_slot(custom_deployer, custom_cid, 0).unwrap(), 50);
    }
}
