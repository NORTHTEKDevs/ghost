//! Where `live_type_verify` finds `SecureApp.swift`.
//!
//! The harness lives in `ghost-macos` and is also compiled into
//! `ghost-session` tests (`#[path]`). `CARGO_MANIFEST_DIR` is whichever crate
//! `cargo test` built, so a path relative to `ghost-macos` misses the file
//! when the test runs from `ghost-session`.

use std::path::{Path, PathBuf};

/// `testapp/SecureApp.swift` for a crate whose manifest is `manifest_dir`.
///
/// Order: this crate's `testapp/` (ghost-macos), the sibling `ghost-macos`
/// crate (ghost-session), then a walk up to a workspace that contains
/// `crates/ghost-macos/testapp/SecureApp.swift`.
pub fn secure_app_swift(manifest_dir: &Path) -> PathBuf {
    let direct = manifest_dir.join("testapp/SecureApp.swift");
    if direct.is_file() {
        return direct;
    }
    let sibling = manifest_dir.join("../ghost-macos/testapp/SecureApp.swift");
    if sibling.is_file() {
        return sibling;
    }
    let mut dir = manifest_dir.to_path_buf();
    loop {
        let candidate = dir.join("crates/ghost-macos/testapp/SecureApp.swift");
        if candidate.is_file() {
            return candidate;
        }
        if !dir.pop() {
            break;
        }
    }
    sibling
}

#[test]
fn the_session_crate_finds_secure_app_swift() {
    let p = secure_app_swift(Path::new(env!("CARGO_MANIFEST_DIR")));
    assert!(
        p.is_file(),
        "live_type_verify could not find SecureApp.swift at {} (manifest {})",
        p.display(),
        env!("CARGO_MANIFEST_DIR")
    );
    assert_eq!(
        p.file_name().and_then(|n| n.to_str()),
        Some("SecureApp.swift")
    );
}

#[test]
fn resolution_prefers_this_crate_then_the_sibling_then_the_workspace() {
    let root = std::env::temp_dir().join(format!("ghost-secure-app-src-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let macos = root.join("crates/ghost-macos/testapp");
    std::fs::create_dir_all(&macos).unwrap();
    let swift = macos.join("SecureApp.swift");
    std::fs::write(&swift, "// fixture\n").unwrap();
    let guard = TempDir(root.clone());

    let from_macos = secure_app_swift(&root.join("crates/ghost-macos"));
    let from_session = secure_app_swift(&root.join("crates/ghost-session"));
    let from_nested = secure_app_swift(&root.join("out/nested"));
    assert_eq!(
        from_macos.canonicalize().unwrap(),
        swift.canonicalize().unwrap()
    );
    assert_eq!(
        from_session.canonicalize().unwrap(),
        swift.canonicalize().unwrap()
    );
    assert_eq!(
        from_nested.canonicalize().unwrap(),
        swift.canonicalize().unwrap()
    );
    drop(guard);
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
