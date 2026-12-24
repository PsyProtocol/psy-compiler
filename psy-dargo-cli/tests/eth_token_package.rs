use std::{fs, path::Path, process::Command};

use psy_interpreter::CompilationArtifact;
use serde_json::Value;

fn run(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}\n{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn make_exports_eth_token_as_an_ordinary_deploy_package() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let work = Path::new(env!("CARGO_TARGET_TMPDIR")).join("eth-token-package");
    let _ = fs::remove_dir_all(&work);

    // Two clean source trees, so neither build can reuse earlier output.
    let [exported, direct] = ["exported", "direct"].map(|name| {
        let tree = work.join(name);
        fs::create_dir_all(&tree).unwrap();
        run(Command::new("cp").arg("-R").args([root.join("Makefile"), root.join("psy-std")]).arg(&tree));
        for package in ["eth_token", "deposit_tree", "protocol_config", "privacy_fingerprints"] {
            let (from, to) = (root.join("psy-precompiles").join(package), tree.join("psy-precompiles").join(package));
            fs::create_dir_all(&to).unwrap();
            run(Command::new("cp").arg("-R").args([from.join("Dargo.toml"), from.join("src")]).arg(to));
        }
        tree
    });

    let dargo = env!("CARGO_BIN_EXE_dargo");
    // `-o build` skips rebuilding dargo: this test already has the binary.
    run(Command::new("make")
        .args(["-o", "build", "eth-token-package"])
        .arg(format!("DARGO={dargo}"))
        .env_remove("MAKEFLAGS")
        .env_remove("MAKELEVEL")
        .current_dir(&exported));

    let config: Value = serde_json::from_slice(&fs::read(root.join("psy-precompiles/precompiles.json")).unwrap()).unwrap();
    let contract = config["contracts"].as_array().unwrap().iter().find(|c| c["name"] == "eth_token").unwrap();
    let mut methods: Vec<_> = contract["method_names"].as_array().unwrap().iter().map(|m| m.as_str().unwrap()).collect();
    let package_dir = direct.join("psy-precompiles/eth_token");
    run(Command::new(dargo)
        .args(["compile", "--contract-name=ETHTokenContractRef", "--method-names"])
        .args(&methods)
        .env("DARGO_STD_PATH", direct.join("psy-std/std.psy"))
        .current_dir(&package_dir));

    let bytes = fs::read(exported.join("target/packages/eth_token.json")).unwrap();
    assert!(bytes == fs::read(package_dir.join("target/eth_token.json")).unwrap(), "export differs from a direct compile");

    let package: CompilationArtifact = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(package.state_tree_height, 32);
    assert_eq!(package.abi.contract.name, "ETHTokenContract");
    assert_eq!(package.circuit_definitions.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), methods);
    methods.sort();
    assert_eq!(package.abi.contract.methods.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), methods);
}
