// Include the generated precompile API - optimized for contract ID lookups
include!(concat!(env!("OUT_DIR"), "/precompile_api.rs"));

// Include the generated precompiled contract constants
include!(concat!(env!("OUT_DIR"), "/precompiled_contracts.rs"));

#[cfg(test)]
mod tests {
    use super::*;

    use psy_vm::dpn::eval::executor::{ExecutionContext, InMemoryStateBackend, StateBackend, VmExecutor};

    const USER_ID: u64 = 524288;
    const MEMBERS: [[u64; 4]; 3] = [[1, 0, 0, 0], [1, 0, 0, 1], [0xffff_ffff_0000_0000, 0, 0, 0]];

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

    fn account_multisig_state(header: [u64; 4], members: [[u64; 4]; 3]) -> InMemoryStateBackend {
        let mut state = InMemoryStateBackend::new();
        state.set_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, 0, header);
        for (index, member) in members.into_iter().enumerate() {
            state.set_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, index as u64 + 1, member);
        }
        state
    }

    fn rotate_account_multisig(state: InMemoryStateBackend, expected: [u64; 4], members: [[u64; 4]; 3], next: [[u64; 4]; 3]) -> (bool, InMemoryStateBackend) {
        let context = ExecutionContext {
            user_id: USER_ID, contract_id: PROTOCOL_CONFIG_CONTRACT_ID as u64, caller_contract_id: PROTOCOL_CONFIG_CONTRACT_ID as u64,
            checkpoint_id: 1, nonce: 1, user_public_key_hash: [0; 4],
            start_session_user_balance: 0,
            session_proof_tree_root: [0; 4],
            transaction_log: Vec::new(),
            transaction_stack_hash: [0; 4],
        };
        let inputs: Vec<u64> = expected.into_iter().chain(members.into_iter().flatten()).chain(next.into_iter().flatten()).collect();
        let mut executor = VmExecutor::new(state.clone());
        let function = get_precompiled_contract_function_by_name("protocol_config", "rotate_account_multisig").unwrap();
        let result = executor.execute(function, &context, &inputs).unwrap();
        let ending = if result.success {
            executor.apply_writes_to_state()
        } else {
            state
        };
        (result.success, ending)
    }

    #[test]
    fn account_multisig_bootstrap_rotation_and_stale_cas() {
        assert_eq!(PROTOCOL_CONFIG_CONTRACT_ID, psy_vm::ups::multisig::MULTISIG_POLICY_CONTRACT_ID);
        let (success, state) = rotate_account_multisig(InMemoryStateBackend::new(), [0; 4], [[0; 4]; 3], MEMBERS);
        assert!(success);
        assert_eq!(state.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, 0).unwrap(), [1, 2, 3, 0]);
        for (index, member) in MEMBERS.into_iter().enumerate() {
            assert_eq!(state.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, index as u64 + 1).unwrap(), member);
        }
        for slot in 4..16 {
            assert_eq!(state.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, slot).unwrap(), [0; 4]);
        }
        let context = ExecutionContext {
            user_id: USER_ID, contract_id: PROTOCOL_CONFIG_CONTRACT_ID as u64, caller_contract_id: PROTOCOL_CONFIG_CONTRACT_ID as u64,
            checkpoint_id: 1, nonce: 1, user_public_key_hash: [0; 4],
            start_session_user_balance: 0,
            session_proof_tree_root: [0; 4],
            transaction_log: Vec::new(),
            transaction_stack_hash: [0; 4],
        };
        let mut reader = VmExecutor::new(state.clone());
        let result = reader.execute(get_precompiled_contract_function_by_name("protocol_config", "account_multisig").unwrap(), &context, &[]).unwrap();
        assert!(result.success);
        assert_eq!(result.outputs, [1, 2, 3, 0].into_iter().chain(MEMBERS.into_iter().flatten()).collect::<Vec<_>>());
        assert!(result.state_writes.is_empty());
        let mut next = MEMBERS;
        next[1][3] = 2;
        let (success, rotated) = rotate_account_multisig(state.clone(), [1, 2, 3, 0], MEMBERS, next);
        assert!(success);
        assert_eq!(rotated.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, 0).unwrap(), [2, 2, 3, 0]);
        assert_eq!(rotated.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, 2).unwrap(), next[1]);
        let last_header = [u32::MAX as u64 - 1, 2, 3, 0];
        let (success, last) = rotate_account_multisig(account_multisig_state(last_header, MEMBERS), last_header, MEMBERS, next);
        assert!(success);
        assert_eq!(last.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, 0).unwrap(), [u32::MAX as u64, 2, 3, 0]);
        assert!(!rotate_account_multisig(rotated, [1, 2, 3, 0], MEMBERS, MEMBERS).0);
        let mut stale_members = MEMBERS;
        stale_members[0][0] = 2;
        assert!(!rotate_account_multisig(state, [1, 2, 3, 0], stale_members, next).0);
    }

    #[test]
    fn account_multisig_preserves_all_member_permutations() {
        for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            let members = order.map(|index| MEMBERS[index]);
            let (success, state) = rotate_account_multisig(InMemoryStateBackend::new(), [0; 4], [[0; 4]; 3], members);
            assert!(success);
            assert_eq!(state.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, 0).unwrap(), [1, 2, 3, 0]);
            for (index, member) in members.into_iter().enumerate() {
                assert_eq!(state.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, index as u64 + 1).unwrap(), member);
            }
            for slot in 4..16 {
                assert_eq!(state.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, slot).unwrap(), [0; 4]);
            }
            let mut next = members;
            next.swap(0, 2);
            assert!(!rotate_account_multisig(state.clone(), [1, 2, 3, 0], next, next).0);
            let (success, rotated) = rotate_account_multisig(state, [1, 2, 3, 0], members, next);
            assert!(success);
            assert_eq!(rotated.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, 0).unwrap(), [2, 2, 3, 0]);
            for (index, member) in next.into_iter().enumerate() {
                assert_eq!(rotated.get_contract_hash(USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64, index as u64 + 1).unwrap(), member);
            }
        }
    }

    #[test]
    fn account_multisig_rejects_invalid_members_and_versions() {
        let header = [1, 2, 3, 0];
        let state = account_multisig_state(header, MEMBERS);
        assert!(!rotate_account_multisig(state.clone(), header, MEMBERS, MEMBERS).0);
        for index in 0..3 {
            let mut zero = MEMBERS;
            zero[index] = [0; 4];
            assert!(!rotate_account_multisig(state.clone(), header, MEMBERS, zero).0);
        }
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            let mut duplicate = MEMBERS;
            duplicate[b] = duplicate[a];
            assert!(!rotate_account_multisig(state.clone(), header, MEMBERS, duplicate).0);
        }
        let mut noncanonical = MEMBERS;
        noncanonical[2][0] = 0xffff_ffff_0000_0001;
        assert!(!rotate_account_multisig(state.clone(), header, MEMBERS, noncanonical).0);
        let mut next = MEMBERS;
        next[1][3] = 2;
        for invalid in [[0, 2, 3, 0], [1, 0, 3, 0], [1, 1, 3, 0], [1, 3, 3, 0], [1, 2, 4, 0], [1, 2, 3, 1], [u32::MAX as u64, 2, 3, 0], [1u64 << 32, 2, 3, 0], [0; 4]] {
            assert!(!rotate_account_multisig(account_multisig_state(invalid, MEMBERS), invalid, MEMBERS, next).0);
        }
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
            user_public_key_hash: [0; 4],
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

    #[test]
    fn protocol_config_multisigs_schedule_tighten_and_validation() {
        let mut state = InMemoryStateBackend::new();
        let make_members = |active: usize, base: u64| -> [[u64; 4]; 8] {
            let mut out = [[0u64; 4]; 8];
            for i in 0..active {
                out[i] = [base + i as u64 + 1, 0, 0, i as u64 + 10];
            }
            out
        };
        let pack_multisig = |version: u64, id: u64, count: u64, threshold: u64, members: [[u64; 4]; 8]| -> Vec<u64> {
            let mut inputs = vec![version, id, count, threshold];
            for m in members {
                inputs.extend_from_slice(&m);
            }
            inputs
        };

        let members_4 = make_members(4, 100);
        // Bootstrap multisig 0 while delay == 0 applies immediately (version 0 -> 1).
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 0, "schedule_multisig", &pack_multisig(0, 0, 4, 2, members_4));
        assert!(ok, "initial schedule_multisig failed: {err:?}");
        state = s;
        let (_, out, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 0, "multisig", &[0]);
        assert_eq!(&out[32..34], &[4, 2]);

        // Set delay = 20 (version 1 -> 2); shortening delay must fail.
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "set_delay", &[1, 20]);
        assert!(ok, "set_delay failed: {err:?}");
        state = s;
        let (ok, _, err, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "set_delay", &[2, 10]);
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("delay cannot be shortened"));

        // Non-governance caller & bounds/member validation.
        let (ok, _, err, _) = exec_protocol_config(&state, USER_ID, 10, "schedule_multisig", &pack_multisig(2, 0, 4, 2, members_4));
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("only the governance account can schedule multisig"));
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_multisig", &pack_multisig(2, 16, 4, 2, members_4)).0);
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_multisig", &pack_multisig(2, 0, 0, 0, [[0; 4]; 8])).0);
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_multisig", &pack_multisig(2, 0, 9, 2, members_4)).0);
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_multisig", &pack_multisig(2, 0, 4, 5, members_4)).0);
        let mut dup = members_4;
        dup[2] = dup[0];
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_multisig", &pack_multisig(2, 0, 4, 2, dup)).0);
        let mut dirty_inactive = members_4;
        dirty_inactive[5] = [9, 9, 9, 9];
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_multisig", &pack_multisig(2, 0, 4, 2, dirty_inactive)).0);

        // Tightening threshold 2 -> 3 applies immediately (version 2 -> 3); lowering via tighten_multisig fails.
        let (ok, _, err, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 12, "tighten_multisig", &[2, 0, 1]);
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("tighten_multisig threshold must be in current_threshold..=count"));
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 12, "tighten_multisig", &[2, 0, 3]);
        assert!(ok, "tighten_multisig failed: {err:?}");
        state = s;
        let (_, out, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 12, "multisig", &[0]);
        assert_eq!(&out[32..34], &[4, 3]);

        // Schedule shrinking to count=2, threshold=2 with rotated members at cp=15 -> activate_at=35 (version 3 -> 4).
        let members_2 = make_members(2, 200);
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 15, "schedule_multisig", &pack_multisig(3, 0, 2, 2, members_2));
        assert!(ok, "schedule_multisig lower failed: {err:?}");
        state = s;
        // Before cp=35, multisig(0) returns current (4, 3, members_4); at cp=35, returns scheduled (2, 2, members_2).
        let (_, m34, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 34, "multisig", &[0]);
        assert_eq!(&m34[32..34], &[4, 3]);
        assert_eq!(&m34[0..4], &members_4[0]);
        let (_, m35, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 35, "multisig", &[0]);
        assert_eq!(&m35[32..34], &[2, 2]);
        assert_eq!(&m35[0..4], &members_2[0]);

        // Repeating identical scheduled multisig at cp=20 preserves activate_at=35 (version 4 -> 5).
        let (ok, _, err, repeated) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 20, "schedule_multisig", &pack_multisig(4, 0, 2, 2, members_2));
        assert!(ok, "repeat schedule_multisig failed: {err:?}");
        let (_, m35_rep, _, _) = exec_protocol_config(&repeated, GOVERNANCE_USER_ID, 35, "multisig", &[0]);
        assert_eq!(&m35_rep[32..34], &[2, 2]);

        // tighten_multisig at cp=20 (threshold 3 -> 4) applies immediately AND clears scheduled change (version 4 -> 5).
        let (ok, _, err, tightened) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 20, "tighten_multisig", &[4, 0, 4]);
        assert!(ok, "tighten_multisig cancel failed: {err:?}");
        let (_, m40, _, _) = exec_protocol_config(&tightened, GOVERNANCE_USER_ID, 40, "multisig", &[0]);
        assert_eq!(&m40[32..34], &[4, 4]);
        assert_eq!(&m40[0..4], &members_4[0]);

        // Unconfigured multisig 1: schedule at cp=15 (activate_at=35), then cancel with tighten_multisig(threshold=0).
        let (ok, _, err, s1) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 15, "schedule_multisig", &pack_multisig(4, 1, 2, 2, members_2));
        assert!(ok, "schedule new multisig 1 failed: {err:?}");
        let (_, m1_34, _, _) = exec_protocol_config(&s1, GOVERNANCE_USER_ID, 34, "multisig", &[1]);
        assert_eq!(&m1_34[32..34], &[0, 0]);
        let (_, m1_35, _, _) = exec_protocol_config(&s1, GOVERNANCE_USER_ID, 35, "multisig", &[1]);
        assert_eq!(&m1_35[32..34], &[2, 2]);
        let (ok, _, err, s1_cancelled) = exec_protocol_config(&s1, GOVERNANCE_USER_ID, 20, "tighten_multisig", &[5, 1, 0]);
        assert!(ok, "cancel unconfigured multisig 1 failed: {err:?}");
        let (_, m1_40, _, _) = exec_protocol_config(&s1_cancelled, GOVERNANCE_USER_ID, 40, "multisig", &[1]);
        assert_eq!(&m1_40[32..34], &[0, 0]);
    }

    #[test]
    fn protocol_config_assets_schedule_tighten_and_cancellation() {
        let mut state = InMemoryStateBackend::new();
        // Bootstrap asset 0 (PSY) and asset 4 (USDT) while delay == 0.
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 0, "schedule_asset", &[0, 0, 0, 1, 100, 10]);
        assert!(ok, "bootstrap psy asset failed: {err:?}");
        state = s;
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 0, "schedule_asset", &[1, 4, 1, 0, 200, 5]);
        assert!(ok, "bootstrap usdt asset failed: {err:?}");
        state = s;
        // Enable delay = 20 (version 2 -> 3).
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 0, "set_delay", &[2, 20]);
        assert!(ok, "set_delay failed: {err:?}");
        state = s;

        // tighten_asset must reject any loosening (unpause, higher limit, shorter cooldown).
        assert_eq!(exec_protocol_config(&state, GOVERNANCE_USER_ID, 50, "tighten_asset", &[3, 0, 0, 100, 10]).2.as_deref(), Some("tighten_asset cannot unpause"));
        assert_eq!(exec_protocol_config(&state, GOVERNANCE_USER_ID, 50, "tighten_asset", &[3, 0, 1, 500, 10]).2.as_deref(), Some("tighten_asset cannot raise limit"));
        assert_eq!(exec_protocol_config(&state, GOVERNANCE_USER_ID, 50, "tighten_asset", &[3, 0, 1, 100, 2]).2.as_deref(), Some("tighten_asset cannot shorten cooldown"));

        // Schedule relaxations (unpause, limit 500, cooldown 2) on PSY at cp=50 -> activate_at=70 (version 3 -> 4).
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 50, "schedule_asset", &[3, 0, 0, 0, 500, 2]);
        assert!(ok, "schedule_asset failed: {err:?}");
        state = s;

        // Before cp=70, asset_rule returns current rule; at cp=70, scheduled change activates.
        let (_, rule69, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 69, "asset_rule", &[0]);
        assert_eq!(rule69, vec![1, 0, 1, 100, 10]);
        let (_, rule70, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 70, "asset_rule", &[0]);
        assert_eq!(rule70, vec![1, 0, 0, 500, 2]);

        // Repeating identical scheduled asset at cp=55 preserves activate_at=70.
        let (ok, _, err, repeated) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 55, "schedule_asset", &[4, 0, 0, 0, 500, 2]);
        assert!(ok, "repeat schedule_asset failed: {err:?}");
        let (_, rep70, _, _) = exec_protocol_config(&repeated, GOVERNANCE_USER_ID, 70, "asset_rule", &[0]);
        assert_eq!(rep70, vec![1, 0, 0, 500, 2]);

        // Changing scheduled asset to limit=800 at cp=60 pushes activate_at to 60 + 20 = 80 (version 5 -> 6).
        let (ok, _, err, pushed) = exec_protocol_config(&repeated, GOVERNANCE_USER_ID, 60, "schedule_asset", &[5, 0, 0, 0, 800, 2]);
        assert!(ok, "push schedule_asset failed: {err:?}");
        let (_, pushed79, _, _) = exec_protocol_config(&pushed, GOVERNANCE_USER_ID, 79, "asset_rule", &[0]);
        assert_eq!(pushed79, vec![1, 0, 1, 100, 10]);
        let (_, pushed80, _, _) = exec_protocol_config(&pushed, GOVERNANCE_USER_ID, 80, "asset_rule", &[0]);
        assert_eq!(pushed80, vec![1, 0, 0, 800, 2]);

        // tighten_asset at cp=65 (limit 100 -> 50) applies immediately AND clears scheduled change (version 6 -> 7).
        let (ok, _, err, tightened) = exec_protocol_config(&pushed, GOVERNANCE_USER_ID, 65, "tighten_asset", &[6, 0, 1, 50, 10]);
        assert!(ok, "tighten_asset failed: {err:?}");
        let (_, t65, _, _) = exec_protocol_config(&tightened, GOVERNANCE_USER_ID, 65, "asset_rule", &[0]);
        assert_eq!(t65, vec![1, 0, 1, 50, 10]);
        let (_, t90, _, _) = exec_protocol_config(&tightened, GOVERNANCE_USER_ID, 90, "asset_rule", &[0]);
        assert_eq!(t90, vec![1, 0, 1, 50, 10]);

        // Re-asserting active rule via schedule_asset also clears scheduled change.
        let (ok, _, err, cancelled) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 55, "schedule_asset", &[4, 0, 0, 1, 100, 10]);
        assert!(ok, "cancel via schedule_asset failed: {err:?}");
        let (_, c80, _, _) = exec_protocol_config(&cancelled, GOVERNANCE_USER_ID, 80, "asset_rule", &[0]);
        assert_eq!(c80, vec![1, 0, 1, 100, 10]);

        // USDT asset 4 stayed completely independent.
        let (_, usdt_rule, _, _) = exec_protocol_config(&tightened, GOVERNANCE_USER_ID, 65, "asset_rule", &[4]);
        assert_eq!(usdt_rule, vec![1, 1, 0, 200, 5]);

        // Bounds & stale CAS checks.
        assert!(!exec_protocol_config(&tightened, GOVERNANCE_USER_ID, 65, "schedule_asset", &[7, 16, 0, 0, 100, 1]).0);
        assert!(!exec_protocol_config(&tightened, GOVERNANCE_USER_ID, 65, "schedule_asset", &[7, 0, 16, 0, 100, 1]).0);
        assert!(!exec_protocol_config(&tightened, GOVERNANCE_USER_ID, 65, "schedule_asset", &[7, 0, 0, 2, 100, 1]).0);
        assert!(!exec_protocol_config(&tightened, GOVERNANCE_USER_ID, 65, "schedule_asset", &[6, 0, 0, 0, 100, 1]).0);
    }

    #[test]
    fn protocol_config_routes_schedule_disable_and_activation() {
        let addr_a: [u64; 8] = [0, 0, 0, 1, 2, 3, 4, 5];
        let addr_b: [u64; 8] = [0, 0, 0, 11, 12, 13, 14, 15];
        let addr_c: [u64; 8] = [0, 0, 0, 0xffff_ffff, 0x8000_0001, 0xdead_beef, 0x7fff_ffff, 0xffff_fffe];
        let zero: [u64; 8] = [0; 8];
        let overwide: [u64; 8] = [0, 0, 1, 1, 2, 3, 4, 5];

        let route_inputs = |version: u64, asset_id: u64, chain_idx: u64, addr: [u64; 8]| -> Vec<u64> {
            let mut v = vec![version, asset_id, chain_idx];
            v.extend_from_slice(&addr);
            v
        };

        let mut state = InMemoryStateBackend::new();
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 0, "set_delay", &[0, 15]);
        assert!(ok, "set_delay failed: {err:?}");
        state = s;

        // Invalid zero / overwide address / out-of-bounds asset / chain rejected by schedule_route.
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_route", &route_inputs(1, 0, 0, zero)).0);
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_route", &route_inputs(1, 0, 0, overwide)).0);
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_route", &route_inputs(1, 16, 0, addr_a)).0);
        assert!(!exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_route", &route_inputs(1, 0, 256, addr_a)).0);

        // Scheduling route (0 -> addr_a) at cp=10 activates at cp=25 (version 1 -> 2).
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_route", &route_inputs(1, 0, 1, addr_a));
        assert!(ok, "schedule_route enable failed: {err:?}");
        state = s;
        // Allocation happens once when first scheduled with positive delay and does not change on activation.
        let (_, meta_scheduled, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "config_meta", &[]);
        assert_eq!(meta_scheduled, vec![2, 15, 1]);
        let (_, r24, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 24, "route_address", &[0, 1]);
        assert_eq!(r24, zero.to_vec());
        let (_, r25, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 25, "route_address", &[0, 1]);
        assert_eq!(r25, addr_a.to_vec());
        let (_, meta_active, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 25, "config_meta", &[]);
        assert_eq!(meta_active, vec![2, 15, 1]);

        // Scheduling route change (addr_a -> addr_b) at cp=30 activates at cp=45 (version 2 -> 3).
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 30, "schedule_route", &route_inputs(2, 0, 1, addr_b));
        assert!(ok, "schedule_route change failed: {err:?}");
        state = s;
        let (_, meta, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 30, "config_meta", &[]);
        assert_eq!(meta, vec![3, 15, 1]);
        let (_, r44, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 44, "route_address", &[0, 1]);
        assert_eq!(r44, addr_a.to_vec());
        let (_, r45, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 45, "route_address", &[0, 1]);
        assert_eq!(r45, addr_b.to_vec());

        // Repeating identical scheduled route addr_b at cp=35 preserves activate_at=45.
        let (ok, _, err, repeated) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 35, "schedule_route", &route_inputs(3, 0, 1, addr_b));
        assert!(ok, "repeat schedule_route failed: {err:?}");
        let (_, rep44, _, _) = exec_protocol_config(&repeated, GOVERNANCE_USER_ID, 44, "route_address", &[0, 1]);
        assert_eq!(rep44, addr_a.to_vec());
        let (_, rep45, _, _) = exec_protocol_config(&repeated, GOVERNANCE_USER_ID, 45, "route_address", &[0, 1]);
        assert_eq!(rep45, addr_b.to_vec());

        // Changing scheduled route to addr_c at cp=35 pushes activate_at to 35 + 15 = 50.
        let (ok, _, err, changed) = exec_protocol_config(&repeated, GOVERNANCE_USER_ID, 35, "schedule_route", &route_inputs(4, 0, 1, addr_c));
        assert!(ok, "change scheduled route failed: {err:?}");
        let (_, chg49, _, _) = exec_protocol_config(&changed, GOVERNANCE_USER_ID, 49, "route_address", &[0, 1]);
        assert_eq!(chg49, addr_a.to_vec());
        let (_, chg50, _, _) = exec_protocol_config(&changed, GOVERNANCE_USER_ID, 50, "route_address", &[0, 1]);
        assert_eq!(chg50, addr_c.to_vec());

        // Boundary round-trip at (asset_id=15, chain_index=255) with high u32 limbs.
        let (ok, _, err, hi_state) = exec_protocol_config(&changed, GOVERNANCE_USER_ID, 35, "schedule_route", &route_inputs(5, 15, 255, addr_c));
        assert!(ok, "boundary schedule_route failed: {err:?}");
        let (_, hi_r50, _, _) = exec_protocol_config(&hi_state, GOVERNANCE_USER_ID, 50, "route_address", &[15, 255]);
        assert_eq!(hi_r50, addr_c.to_vec());
        let (_, hi_meta, _, _) = exec_protocol_config(&hi_state, GOVERNANCE_USER_ID, 50, "config_meta", &[]);
        assert_eq!(hi_meta, vec![6, 15, 2]);

        // Re-asserting active addr_a at cp=35 cancels scheduled addr_b.
        let (ok, _, err, cancelled) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 35, "schedule_route", &route_inputs(3, 0, 1, addr_a));
        assert!(ok, "cancel route via schedule_route failed: {err:?}");
        let (_, c50, _, _) = exec_protocol_config(&cancelled, GOVERNANCE_USER_ID, 50, "route_address", &[0, 1]);
        assert_eq!(c50, addr_a.to_vec());

        // disable_route at cp=35 applies IMMEDIATELY and clears scheduled addr_b!
        let (ok, _, err, disabled) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 35, "disable_route", &[3, 0, 1]);
        assert!(ok, "disable_route failed: {err:?}");
        let (_, d35, _, _) = exec_protocol_config(&disabled, GOVERNANCE_USER_ID, 35, "route_address", &[0, 1]);
        assert_eq!(d35, zero.to_vec());
        let (_, d60, _, _) = exec_protocol_config(&disabled, GOVERNANCE_USER_ID, 60, "route_address", &[0, 1]);
        assert_eq!(d60, zero.to_vec());
    }

    #[test]
    fn protocol_config_sparse_occupancy_budget_and_exhaustion() {
        let mut state = InMemoryStateBackend::new();
        let mut version: u64 = 0;

        // 1. Fill all 16 multisigs + multisig_changes (16 * 18 = 288 IMT entries).
        for multisig_id in 0..16u64 {
            let mut inputs = vec![version, multisig_id, 1, 1];
            inputs.extend_from_slice(&[multisig_id + 1, 0, 0, 1]);
            for _ in 1..8 {
                inputs.extend_from_slice(&[0, 0, 0, 0]);
            }
            let (ok, _, err, next) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "schedule_multisig", &inputs);
            assert!(ok, "schedule_multisig {multisig_id} failed: {err:?}");
            state = next;
            version += 1;
        }

        // 2. Fill all 16 assets + asset_changes (16 * 3 = 48 IMT entries).
        for asset_id in 0..16u64 {
            let (ok, _, err, next) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "schedule_asset", &[version, asset_id, 0, 0, 1_000, 0]);
            assert!(ok, "schedule_asset {asset_id} failed: {err:?}");
            state = next;
            version += 1;
        }

        // 3. Fill all 172 sparse route slots (172 * 4 = 688 IMT entries -> 1024 exact total).
        for route_idx in 0..172u64 {
            let asset_id = route_idx / 16;
            let chain_idx = route_idx % 16;
            let addr: [u64; 8] = [0, 0, 0, 1, 0, 0, asset_id + 1, chain_idx + 1];
            let mut inputs = vec![version, asset_id, chain_idx];
            inputs.extend_from_slice(&addr);
            let (ok, _, err, next) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "schedule_route", &inputs);
            assert!(ok, "schedule_route #{route_idx} failed: {err:?}");
            state = next;
            version += 1;
        }

        let (_, meta, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "config_meta", &[]);
        assert_eq!(meta, vec![version, 0, 172]);
        assert_eq!(state.imt_entries_for(GOVERNANCE_USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64).count(), 1024);

        // 4. 173rd distinct route fails closed without exhausting IMT budget.
        let mut overflow_inputs = vec![version, 15, 255];
        overflow_inputs.extend_from_slice(&[0, 0, 0, 9, 8, 7, 6, 5]);
        let (ok, _, err, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "schedule_route", &overflow_inputs);
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("configured route capacity reached"));

        // 5. Idempotent disable_route on an unconfigured route stays zero-cost.
        let (ok, _, err, next) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "disable_route", &[version, 15, 255]);
        assert!(ok, "idempotent disable_route on unconfigured route must succeed: {err:?}");
        state = next;
        version += 1;
        let (_, meta, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "config_meta", &[]);
        assert_eq!(meta, vec![version, 0, 172]);
        assert_eq!(state.imt_entries_for(GOVERNANCE_USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64).count(), 1024);

        // 6. Disabling then re-scheduling an already-allocated route at 172/172 succeeds in place without double-counting.
        let (ok, _, err, next) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "disable_route", &[version, 0, 0]);
        assert!(ok, "disable_route at cap failed: {err:?}");
        state = next;
        version += 1;
        let mut reenable_existing = vec![version, 0, 0];
        reenable_existing.extend_from_slice(&[0, 0, 0, 7, 7, 7, 7, 7]);
        let (ok, _, err, next) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "schedule_route", &reenable_existing);
        assert!(ok, "re-schedule existing route at cap failed: {err:?}");
        state = next;
        version += 1;
        let (_, meta, _, _) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 1, "config_meta", &[]);
        assert_eq!(meta, vec![version, 0, 172]);
        assert_eq!(state.imt_entries_for(GOVERNANCE_USER_ID, PROTOCOL_CONFIG_CONTRACT_ID as u64).count(), 1024);
    }

    #[test]
    fn protocol_config_artifact_and_abi_agree() {
        let artifact: serde_json::Value = serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/protocol_config.json"))).unwrap();
        let abi: serde_json::Value = serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/protocol_config.abi.json"))).unwrap();
        assert_eq!(artifact["state_tree_height"], 11);
        assert_eq!(abi["contract"]["state_tree_height"], 11);
        assert_eq!(artifact["abi"], abi);
        let mut methods = list_contract_methods("protocol_config");
        methods.sort();
        assert_eq!(
            methods,
            [
                "account_multisig",
                "asset_rule",
                "config_meta",
                "disable_route",
                "multisig",
                "rotate_account_multisig",
                "route_address",
                "schedule_asset",
                "schedule_multisig",
                "schedule_route",
                "set_delay",
                "tighten_asset",
                "tighten_multisig",
            ]
        );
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
        let asset_rule = get_precompiled_contract_function_by_name("protocol_config", "asset_rule");
        let schedule_asset = get_precompiled_contract_function_by_name("protocol_config", "schedule_asset");
        let faucet = get_precompiled_contract_function_by_name("faucet", "faucet");

        if let Some(mint_func) = mint {
            println!("Found mint function with method_id: {}", mint_func.method_id);
            assert_eq!(mint_func.name, "mint");
        }

        if let Some(rule_func) = asset_rule {
            println!("Found asset_rule function with method_id: {}", rule_func.method_id);
            assert_eq!(rule_func.name, "asset_rule");
        }
        assert!(schedule_asset.is_some());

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

        if !config_methods.is_empty() {
            assert!(config_methods.contains(&"multisig".to_string()));
            assert!(config_methods.contains(&"asset_rule".to_string()));
            assert!(config_methods.contains(&"route_address".to_string()));
            assert!(config_methods.contains(&"schedule_asset".to_string()));
            assert!(config_methods.contains(&"schedule_route".to_string()));
            assert_eq!(config_methods.len(), 13);
        }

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
    fn token_and_usdt_cp0_withdrawal_enforces_cooldown_and_usdt_omits_mint() {
        assert!(get_precompiled_contract_function_by_name("usdt_token", "mint").is_none());

        const WITHDRAWER_ID: u64 = 42;
        const TOKEN_CID: u64 = 0;
        const USDT_CID: u64 = 4;
        const PSY_L1_ADDR: [u64; 8] = [0, 0, 0, 1, 2, 3, 4, 5];
        const USDT_L1_ADDR: [u64; 8] = [0, 0, 0, 6, 7, 8, 9, 10];
        const RECIPIENT: [u64; 8] = [0, 0, 0, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE];

        let mut state = InMemoryStateBackend::new();
        state.set_slot(WITHDRAWER_ID, TOKEN_CID, 0, 500);
        state.set_slot(WITHDRAWER_ID, USDT_CID, 0, 500);

        // Bootstrap PSY (asset_id=0) & USDT (asset_id=4) assets and routes with delay=0 at cp=0.
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 0, "schedule_asset", &[0, TOKEN_CID, 0, 0, 1_000, 5]);
        assert!(ok, "bootstrap psy asset failed: {err:?}");
        state = s;
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 0, "schedule_asset", &[1, USDT_CID, 0, 0, 1_000, 5]);
        assert!(ok, "bootstrap usdt asset failed: {err:?}");
        state = s;
        let schedule_route = |state: &InMemoryStateBackend, version: u64, asset_id: u64, chain_idx: u64, l1_addr: [u64; 8]| -> InMemoryStateBackend {
            let mut inputs = vec![version, asset_id, chain_idx];
            inputs.extend_from_slice(&l1_addr);
            let (ok, _, err, next) = exec_protocol_config(state, GOVERNANCE_USER_ID, 0, "schedule_route", &inputs);
            assert!(ok, "schedule_route failed: {err:?}");
            next
        };
        state = schedule_route(&state, 2, TOKEN_CID, 0, PSY_L1_ADDR);
        state = schedule_route(&state, 3, USDT_CID, 0, USDT_L1_ADDR);

        let run_withdraw = |state: &InMemoryStateBackend, contract: &str, cid: u64, l1_addr: [u64; 8], cp: u64, nonce_lo: u64| -> (bool, Option<String>, InMemoryStateBackend) {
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
            let mut inputs = vec![0]; // destination_chain_index = 0
            inputs.extend_from_slice(&l1_addr);
            inputs.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 10]); // amount = 10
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

        // First withdrawal at checkpoint 0 succeeds and records `0 + 1 = 1`.
        let (ok0, err0, state) = run_withdraw(&state, "token", TOKEN_CID, PSY_L1_ADDR, 0, 1);
        assert!(ok0, "first withdrawal at cp=0 must succeed: {err0:?}");

        // Second withdrawal at cp=0 or cp=4 must fail cooldown on both PSY and USDT (#557).
        assert!(!run_withdraw(&state, "token", TOKEN_CID, PSY_L1_ADDR, 0, 2).0, "repeat cp=0 PSY withdraw must fail cooldown");
        assert!(!run_withdraw(&state, "usdt_token", USDT_CID, USDT_L1_ADDR, 0, 3).0, "cross-token cp=0 USDT withdraw must fail cooldown");
        assert!(!run_withdraw(&state, "usdt_token", USDT_CID, USDT_L1_ADDR, 4, 4).0, "cp=4 USDT withdraw before cooldown=5 must fail");

        // At cp=5 (`5 + 1 >= 1 + 5`), USDT withdrawal succeeds and records `5 + 1 = 6`.
        let (ok5, err5, state) = run_withdraw(&state, "usdt_token", USDT_CID, USDT_L1_ADDR, 5, 5);
        assert!(ok5, "cp=5 USDT withdraw at cooldown boundary must succeed: {err5:?}");
        assert!(!run_withdraw(&state, "token", TOKEN_CID, PSY_L1_ADDR, 9, 6).0, "cp=9 PSY withdraw before cp=10 must fail");
        assert!(run_withdraw(&state, "token", TOKEN_CID, PSY_L1_ADDR, 10, 7).0, "cp=10 PSY withdraw must succeed");

        // Zero cooldown allows immediate repeat even at checkpoint 0 (`0 + 1 >= 1 + 0`).
        let (ok, _, err, mut zero_cd) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 0, "schedule_asset", &[4, TOKEN_CID, 0, 0, 1_000, 0]);
        assert!(ok, "zero cooldown update failed: {err:?}");
        zero_cd.set_slot(WITHDRAWER_ID, TOKEN_CID, 1, 0);
        zero_cd.set_slot(WITHDRAWER_ID, USDT_CID, 1, 0);
        let (ok_z1, err_z1, zero_cd) = run_withdraw(&zero_cd, "token", TOKEN_CID, PSY_L1_ADDR, 0, 8);
        assert!(ok_z1, "first cp=0 withdraw with cooldown=0 must succeed: {err_z1:?}");
        assert!(run_withdraw(&zero_cd, "token", TOKEN_CID, PSY_L1_ADDR, 0, 9).0, "repeat cp=0 withdraw with cooldown=0 must succeed");
    }

    #[test]
    fn token_and_usdt_withdraw_reads_scheduled_asset_and_route_rules() {
        const WITHDRAWER_ID: u64 = 43;
        const TOKEN_CID: u64 = 0;
        const USDT_CID: u64 = 4;
        const PSY_ADDR_A: [u64; 8] = [0, 0, 0, 1, 2, 3, 4, 5];
        const PSY_ADDR_B: [u64; 8] = [0, 0, 0, 10, 20, 30, 40, 50];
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

        let route_inputs = |version: u64, asset_id: u64, chain_idx: u64, addr: [u64; 8]| -> Vec<u64> {
            let mut v = vec![version, asset_id, chain_idx];
            v.extend_from_slice(&addr);
            v
        };

        // Unconfigured asset fails closed.
        let (ok, err, _) = run_withdraw(&state, "token", TOKEN_CID, 1, PSY_ADDR_A, 50, 10, 1);
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("asset is not configured"));

        // Enable delay = 10 first (version 0 -> 1).
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 5, "set_delay", &[0, 10]);
        assert!(ok, "set_delay failed: {err:?}");
        state = s;

        // Schedule PSY (asset 0) + route on chain 1 at cp=10 -> activate_at=20 (versions 1->2->3).
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_asset", &[1, TOKEN_CID, 0, 0, 100, 0]);
        assert!(ok, "schedule psy asset failed: {err:?}");
        state = s;
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_route", &route_inputs(2, TOKEN_CID, 1, PSY_ADDR_A));
        assert!(ok, "schedule psy route failed: {err:?}");
        state = s;

        // Schedule USDT (asset 4) + route on chain 1 at cp=10 -> activate_at=20 (versions 3->4->5).
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_asset", &[3, USDT_CID, 0, 0, 200, 0]);
        assert!(ok, "schedule usdt asset failed: {err:?}");
        state = s;
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 10, "schedule_route", &route_inputs(4, USDT_CID, 1, USDT_ADDR));
        assert!(ok, "schedule usdt route failed: {err:?}");
        state = s;

        // At cp=19 (before activate_at=20): PSY is still unconfigured (blocked).
        let (ok, err, _) = run_withdraw(&state, "token", TOKEN_CID, 1, PSY_ADDR_A, 50, 19, 1);
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("asset is not configured"));

        // At cp=20: both PSY limit=100 & route=PSY_ADDR_A activate -> withdraw 100 succeeds, 101 fails.
        let (ok, err, _) = run_withdraw(&state, "token", TOKEN_CID, 1, PSY_ADDR_A, 101, 20, 2);
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("amount exceeds per-withdrawal limit"));
        // USDT address cannot be used for PSY.
        let (ok, err, _) = run_withdraw(&state, "token", TOKEN_CID, 1, USDT_ADDR, 50, 20, 3);
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("l1 token address does not match governance mapping"));
        let (ok, err, state) = run_withdraw(&state, "token", TOKEN_CID, 1, PSY_ADDR_A, 100, 20, 4);
        assert!(ok, "activated PSY withdraw must succeed: {err:?}");

        // Schedule route change PSY_ADDR_A -> PSY_ADDR_B at cp=25 (activate_at=35) and limit raise 100 -> 500 (activate_at=35).
        let (ok, _, err, s) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 25, "schedule_route", &route_inputs(5, TOKEN_CID, 1, PSY_ADDR_B));
        assert!(ok, "schedule psy route change failed: {err:?}");
        let (ok, _, err, s) = exec_protocol_config(&s, GOVERNANCE_USER_ID, 25, "schedule_asset", &[6, TOKEN_CID, 0, 0, 500, 0]);
        assert!(ok, "schedule psy limit raise failed: {err:?}");
        let state = s;

        // At cp=34: old route PSY_ADDR_A & old limit 100 still active; new route PSY_ADDR_B rejected.
        assert!(!run_withdraw(&state, "token", TOKEN_CID, 1, PSY_ADDR_B, 50, 34, 5).0);
        assert!(!run_withdraw(&state, "token", TOKEN_CID, 1, PSY_ADDR_A, 250, 34, 6).0);
        let (ok, err, state) = run_withdraw(&state, "token", TOKEN_CID, 1, PSY_ADDR_A, 100, 34, 7);
        assert!(ok, "old route before activation must still work: {err:?}");

        // At cp=35: new route PSY_ADDR_B & new limit 500 activate; old route PSY_ADDR_A rejected.
        assert!(!run_withdraw(&state, "token", TOKEN_CID, 1, PSY_ADDR_A, 50, 35, 8).0);
        let (ok, err, state) = run_withdraw(&state, "token", TOKEN_CID, 1, PSY_ADDR_B, 500, 35, 9);
        assert!(ok, "activated route B & limit 500 must succeed: {err:?}");

        // Immediate tightening via tighten_asset: pause PSY at cp=40 -> PSY blocked immediately, USDT still works!
        let (ok, _, err, paused_psy) = exec_protocol_config(&state, GOVERNANCE_USER_ID, 40, "tighten_asset", &[7, TOKEN_CID, 1, 500, 0]);
        assert!(ok, "tighten_asset pause psy failed: {err:?}");
        let (ok, err, _) = run_withdraw(&paused_psy, "token", TOKEN_CID, 1, PSY_ADDR_B, 10, 40, 10);
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("withdrawals are paused"));
        let (ok, err, _) = run_withdraw(&paused_psy, "usdt_token", USDT_CID, 1, USDT_ADDR, 150, 40, 11);
        assert!(ok, "USDT must stay unpaused when only PSY is paused: {err:?}");

        // Schedule PSY unpause at cp=40 (activate_at=50): blocked at cp=49, succeeds at cp=50.
        let (ok, _, err, unpausing) = exec_protocol_config(&paused_psy, GOVERNANCE_USER_ID, 40, "schedule_asset", &[8, TOKEN_CID, 0, 0, 500, 0]);
        assert!(ok, "schedule psy unpause failed: {err:?}");
        assert!(!run_withdraw(&unpausing, "token", TOKEN_CID, 1, PSY_ADDR_B, 10, 49, 12).0);
        let (ok, err, _) = run_withdraw(&unpausing, "token", TOKEN_CID, 1, PSY_ADDR_B, 10, 50, 13);
        assert!(ok, "PSY unpause at cp=50 must succeed: {err:?}");

        // Immediate disable_route at cp=50 blocks PSY immediately!
        let (ok, _, err, disabled) = exec_protocol_config(&unpausing, GOVERNANCE_USER_ID, 50, "disable_route", &[9, TOKEN_CID, 1]);
        assert!(ok, "disable_route psy failed: {err:?}");
        let (ok, err, _) = run_withdraw(&disabled, "token", TOKEN_CID, 1, PSY_ADDR_B, 10, 50, 14);
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("destination chain is not enabled for this token"));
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
    fn test_api_performance() {
        use std::time::Instant;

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
}
