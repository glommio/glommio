#[cfg(feature = "version-compatibility")]
mod public_api_snapshot {
    use std::sync::Mutex;

    const NIGHTLY: &str = "nightly-2026-06-11";
    const SNAPSHOT_PATH: &str = "./tests/snapshots/public-api.txt";
    const BYTES_SNAPSHOT_PATH: &str = "./tests/snapshots/public-api-bytes.txt";

    /// Serializes `rustdoc_json` builds in the same process so both snapshot
    /// tests do not overwrite `target/doc/glommio.json` concurrently.
    static RUSTDOC_LOCK: Mutex<()> = Mutex::new(());

    /// Verifies that the default-feature public API matches the committed
    /// snapshot.
    ///
    /// Run with `UPDATE_SNAPSHOTS=yes` to refresh the snapshot after
    /// intentional API changes.
    #[test]
    fn public_api() {
        let _guard = RUSTDOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        rustup_toolchain::install(NIGHTLY).unwrap();
        let rustdoc_json = rustdoc_json::Builder::default()
            .toolchain(NIGHTLY)
            .build()
            .unwrap();
        let public_api = public_api::Builder::from_rustdoc_json(rustdoc_json)
            .build()
            .unwrap();
        public_api.assert_eq_or_update(SNAPSHOT_PATH);
    }

    /// Verifies that the `bytes`-feature public API matches the committed
    /// snapshot.
    ///
    /// Run with `UPDATE_SNAPSHOTS=yes` to refresh the snapshot after
    /// intentional API changes.
    #[test]
    fn public_api_bytes() {
        let _guard = RUSTDOC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        rustup_toolchain::install(NIGHTLY).unwrap();
        let rustdoc_json = rustdoc_json::Builder::default()
            .toolchain(NIGHTLY)
            .features(["bytes"])
            .build()
            .unwrap();
        let public_api = public_api::Builder::from_rustdoc_json(rustdoc_json)
            .build()
            .unwrap();
        public_api.assert_eq_or_update(BYTES_SNAPSHOT_PATH);
    }
}
