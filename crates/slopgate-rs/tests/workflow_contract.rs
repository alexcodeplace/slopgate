use std::fs;
use std::path::Path;

#[test]
fn reusable_workflow_defaults_to_disposable_github_runner_and_runs_full_chain() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workflow = fs::read_to_string(root.join(".github/workflows/slopgate.yml")).unwrap();
    assert!(workflow.contains("workflow_call:"));
    assert!(workflow.contains("runs-on: ubuntu-24.04"));
    assert!(workflow.contains("slopgate-version:"));
    assert!(workflow.contains("required: true"));
    assert!(workflow.contains("slopgate capabilities"));
    assert!(workflow.contains("Explicit project tool provisioning"));
    assert!(!workflow.contains("runner-json"));
    assert!(
        !workflow.contains("github.event.pull_request.head.repo.full_name == github.repository")
    );
    assert!(workflow.contains("persist-credentials: false"));
    let self_test = workflow.find("slopgate --self-test").unwrap();
    let harvest = workflow.find("slopgate harvest --check").unwrap();
    let scan = workflow
        .find("slopgate scan --scope repo --tier commit --format github")
        .unwrap();
    assert!(self_test < harvest && harvest < scan);
}

#[test]
fn release_smokes_staged_native_binary_before_handover() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workflow = fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap();
    let stage = workflow
        .find("node scripts/build-npm-packages.mjs --stage")
        .unwrap();
    let smoke = workflow
        .find("node scripts/build-npm-packages.mjs --smoke")
        .unwrap();
    let handover = workflow.find("actions/cache/save@").unwrap();
    assert!(stage < smoke && smoke < handover);
    assert!(!workflow.contains("actions/upload-artifact"));
}

#[test]
fn release_proves_its_npm_identity_before_publishing_and_uses_no_stored_token() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workflow = fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap();
    let dry_run = workflow.find("npm publish --dry-run").unwrap();
    let identity = workflow
        .find("Successfully retrieved and set token")
        .unwrap();
    let publish = workflow.find("npm publish --provenance").unwrap();
    assert!(dry_run < identity && identity < publish);
    assert!(workflow.contains("id-token: write"));
    assert!(!workflow.contains("secrets."));
}
