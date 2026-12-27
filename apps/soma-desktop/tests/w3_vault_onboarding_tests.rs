use std::fs;
use std::path::PathBuf;

fn desktop_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn secret_vault_is_split_into_five_bounded_modules() {
    let root = desktop_root();
    let old_file = root.join("src/server/secret_vault.rs");
    assert!(
        !old_file.exists(),
        "legacy single-file secret_vault.rs must be removed"
    );

    let vault_dir = root.join("src/server/secret_vault");
    let expected = [
        "mod.rs",
        "windows_dpapi.rs",
        "macos_keychain.rs",
        "linux_secret.rs",
        "local_discovery.rs",
    ];
    for name in expected {
        let path = vault_dir.join(name);
        assert!(path.is_file(), "missing vault module: {}", path.display());
        let text = fs::read_to_string(&path).expect("read vault module");
        let lines = text.lines().count();
        assert!(
            lines <= 250,
            "{} has {lines} lines (limit is 250)",
            path.display()
        );
    }
}

#[test]
fn onboarding_js_is_dom_safe_offline_and_three_steps() {
    let path = desktop_root().join("ui/onboarding.js");
    let text = fs::read_to_string(&path).expect("read onboarding.js");
    let lines = text.lines().count();
    assert!(lines <= 380, "onboarding.js has {lines} lines (limit 380)");

    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
    ] {
        assert!(
            !text.contains(forbidden),
            "onboarding.js must not contain {forbidden}"
        );
    }

    for cdn in [
        "http://",
        "https://",
        "cdn.",
        "unpkg.com",
        "jsdelivr.net",
        "googleapis.com",
    ] {
        assert!(
            !text.contains(cdn),
            "onboarding.js must not reference external URL/CDN: {cdn}"
        );
    }

    for required in [
        "soma.onboarding.dismissed.v1",
        "onboarding-dialog",
        "soma-dialog",
        "discoverLocalModels",
        "getVaultStatus",
        "pickFolder",
        "safe_auto",
        "plan_only",
        "auto_edit",
        "initOnboarding",
        "openOnboardingWizard",
    ] {
        assert!(
            text.contains(required),
            "onboarding.js missing expected marker: {required}"
        );
    }
}
