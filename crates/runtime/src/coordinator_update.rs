//! Update the coordinator zomes of an installed app in place.
//!
//! The conductor keeps running the coordinator zomes an app was installed with.
//! When a new version of the app bundles a hApp whose coordinators changed but
//! whose integrity zomes did not, [`Runtime::update_app_coordinators`] swaps the
//! changed coordinators into every cell of the installed app. The app is never
//! reinstalled, so its DNA hashes, source chains and networks stay as they are.

use crate::{ConductorError, Runtime, RuntimeError, RuntimeResult};
use holochain::conductor::api::CellInfo;
use holochain::prelude::{
    AppBundle, AppBundleError, AppStatus, CellId, CoordinatorZomes, DnaBundle, DnaDef,
    DnaDefHashed, DnaFile, DnaModifiersOpt, DnaWasmHashed, HasHash, InstalledAppId, RoleName,
    ZomeName,
};
use log::{info, warn};
use std::collections::{BTreeMap, BTreeSet};

/// What [`Runtime::update_app_coordinators`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordinatorUpdateOutcome {
    /// The installed coordinator zomes already match the bundle.
    UpToDate,

    /// The coordinator zomes of these cells were replaced by the bundle's.
    Updated {
        cells: Vec<CellId>,
        /// Whether the app now runs the new code.
        restart: AppRestart,
    },

    /// The bundle does not match the installed app, which was left untouched.
    Incompatible { reason: String },
}

/// Whether an app was restarted to run its updated coordinator zomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppRestart {
    /// The app was enabled, and was disabled and enabled again: it runs the new code.
    Restarted,

    /// The app was disabled and stays disabled. It runs the new code once enabled.
    NotEnabled,

    /// The coordinator zomes were updated, but restarting the app failed, so it
    /// may be left disabled. Enable it with [`Runtime::enable_app`] (disabling
    /// it first if it is still enabled) to run the new code. Calling
    /// [`Runtime::update_app_coordinators`] again would not, as the cells
    /// already match the bundle.
    Failed { error: String },
}

/// The coordinator zomes to replace in one cell.
struct CellUpdate {
    cell_id: CellId,
    zomes: CoordinatorZomes,
    wasms: Vec<DnaWasmHashed>,
}

impl Runtime {
    /// Update the coordinator zomes of an installed app to those in a hApp bundle.
    ///
    /// Every provisioned and cloned cell is compared with the bundle, and only the
    /// coordinator zomes that differ are replaced. Nothing is changed unless, for
    /// every cell, the bundle's integrity zomes are identical and the bundle's DNA,
    /// given the cell's installed modifiers, hashes to the cell's DNA hash. The
    /// bundle's own network seed and properties are never applied.
    ///
    /// If anything was updated and the app is enabled, it is disabled and enabled
    /// again so its cells run the new code. A failed restart does not make this
    /// return an error, as the update has happened: it is reported as
    /// [`AppRestart::Failed`], and the caller has to enable the app.
    ///
    /// Calls are serialized, from reading the app to the end of the restart, as
    /// the conductor does not support concurrent coordinator updates. A clone
    /// cell created through another path while an update runs may keep its old
    /// coordinators; the next call updates it.
    pub async fn update_app_coordinators(
        &self,
        installed_app_id: InstalledAppId,
        happ_bytes: &[u8],
    ) -> RuntimeResult<CoordinatorUpdateOutcome> {
        let _lock = self.coordinator_update_lock.lock().await;
        self.conductor.check_running()?;
        let app = self
            .conductor
            .get_app_info(&installed_app_id)
            .await?
            .ok_or_else(|| ConductorError::AppNotInstalled(installed_app_id.clone()))?;
        let bundle_dnas = bundle_dna_files(happ_bytes).await?;

        // Compare every cell before changing any, so a mismatch anywhere leaves
        // the whole app untouched.
        let installed_roles: BTreeSet<&RoleName> = app.cell_info.keys().collect();
        let bundle_roles: BTreeSet<&RoleName> = bundle_dnas.keys().collect();
        if installed_roles != bundle_roles {
            return Ok(incompatible(
                &installed_app_id,
                format!(
                    "the bundle has roles {bundle_roles:?}, the app has roles {installed_roles:?}"
                ),
            ));
        }

        let mut updates = Vec::new();
        let mut removed = BTreeSet::new();
        for (role_name, cells) in &app.cell_info {
            let Some(bundle_dna) = &bundle_dnas[role_name] else {
                return Ok(incompatible(
                    &installed_app_id,
                    format!("role {role_name} has no DNA in the bundle"),
                ));
            };

            for cell in cells {
                let cell_id = match cell {
                    CellInfo::Provisioned(cell) => &cell.cell_id,
                    CellInfo::Cloned(cell) => &cell.cell_id,
                    CellInfo::Stem(_) => continue,
                };
                // From the database rather than the ribosome store, which only
                // holds the DNAs of running cells.
                let installed = self
                    .conductor
                    .get_dna_definition(cell_id)
                    .await?
                    .ok_or_else(|| ConductorError::DnaDefMissing(cell_id.clone()))?;

                if let Some(reason) = integrity_mismatch(cell_id, &installed, bundle_dna.dna_def())
                {
                    return Ok(incompatible(&installed_app_id, reason));
                }

                removed.extend(removed_coordinators(&installed, bundle_dna.dna_def()));
                let update = changed_coordinators(cell_id, &installed, bundle_dna).await?;
                if !update.zomes.is_empty() {
                    updates.push(update);
                }
            }
        }

        if !removed.is_empty() {
            warn!(
                "Coordinator zomes {removed:?} of app {installed_app_id} are not in its bundle, \
                 but cannot be removed and stay installed"
            );
        }
        if updates.is_empty() {
            return Ok(CoordinatorUpdateOutcome::UpToDate);
        }

        let mut cells = Vec::with_capacity(updates.len());
        for CellUpdate {
            cell_id,
            zomes,
            wasms,
        } in updates
        {
            self.conductor
                .update_coordinators(cell_id.clone(), zomes, wasms)
                .await?;
            cells.push(cell_id);
        }

        // The update has happened, so a failed restart is reported in the
        // outcome rather than as an error: the caller has to enable the app.
        let restart = if app.status == AppStatus::Enabled {
            match self.restart_app(installed_app_id.clone()).await {
                Ok(()) => AppRestart::Restarted,
                Err(e) => {
                    warn!(
                        "Updated the coordinator zomes of app {installed_app_id}, \
                         but failed to restart it: {e}"
                    );
                    AppRestart::Failed {
                        error: e.to_string(),
                    }
                }
            }
        } else {
            AppRestart::NotEnabled
        };

        info!(
            "Updated the coordinator zomes of app {installed_app_id} in {} cell(s), restart: {restart:?}",
            cells.len()
        );
        Ok(CoordinatorUpdateOutcome::Updated { cells, restart })
    }

    /// Disable and enable an app, so its cells start again with their current code.
    async fn restart_app(&self, installed_app_id: InstalledAppId) -> RuntimeResult<()> {
        self.disable_app(installed_app_id.clone()).await?;
        self.enable_app(installed_app_id).await?;
        Ok(())
    }
}

fn incompatible(installed_app_id: &InstalledAppId, reason: String) -> CoordinatorUpdateOutcome {
    warn!("Not updating the coordinator zomes of app {installed_app_id}: {reason}");
    CoordinatorUpdateOutcome::Incompatible { reason }
}

/// The DNA of each role in a hApp bundle, or `None` for a role whose DNA is not
/// in the bundle.
async fn bundle_dna_files(happ_bytes: &[u8]) -> RuntimeResult<BTreeMap<RoleName, Option<DnaFile>>> {
    let bundle = AppBundle::unpack(happ_bytes)?.into_inner();

    let mut dna_files = BTreeMap::new();
    for role in bundle.manifest().app_roles() {
        let dna_file = match &role.dna.path {
            Some(path) => {
                let bytes = bundle.get_resource(path).ok_or_else(|| {
                    RuntimeError::InvalidArguments(format!(
                        "DNA {path} of role {} is missing from the bundle",
                        role.name
                    ))
                })?;
                let (dna_file, _) = DnaBundle::unpack(bytes.as_ref())
                    .map_err(AppBundleError::from)?
                    .into_dna_file(DnaModifiersOpt::none())
                    .await
                    .map_err(AppBundleError::from)?;
                Some(dna_file)
            }
            None => None,
        };
        dna_files.insert(role.name, dna_file);
    }

    Ok(dna_files)
}

/// Why a bundle's DNA must not update an installed cell, if it must not.
fn integrity_mismatch(cell_id: &CellId, installed: &DnaDef, bundle: &DnaDef) -> Option<String> {
    if bundle.integrity_zomes != installed.integrity_zomes {
        return Some(format!(
            "the integrity zomes of cell {cell_id:?} differ from the bundle's"
        ));
    }

    // A DNA hash covers only the modifiers and the integrity zomes. Given the
    // cell's installed modifiers, the bundle's DNA must hash to exactly the
    // cell's DNA hash.
    let bundle_dna = DnaDefHashed::from_content_sync(DnaDef {
        modifiers: installed.modifiers.clone(),
        ..bundle.clone()
    });
    (bundle_dna.as_hash() != cell_id.dna_hash()).then(|| {
        format!(
            "the bundle's DNA hash {} differs from cell {cell_id:?}",
            bundle_dna.as_hash()
        )
    })
}

/// The coordinator zomes of a bundle's DNA that are new or differ from those
/// installed in a cell.
async fn changed_coordinators(
    cell_id: &CellId,
    installed: &DnaDef,
    bundle: &DnaFile,
) -> RuntimeResult<CellUpdate> {
    let mut zomes = Vec::new();
    let mut wasms = Vec::new();
    for (name, def) in &bundle.dna_def().coordinator_zomes {
        let unchanged = installed
            .coordinator_zomes
            .iter()
            .any(|(installed_name, installed_def)| installed_name == name && installed_def == def);
        if !unchanged {
            let wasm = bundle
                .get_wasm_for_zome(name)
                .map_err(AppBundleError::from)?
                .clone();
            zomes.push((name.clone(), def.clone()));
            wasms.push(DnaWasmHashed::from_content(wasm).await);
        }
    }

    Ok(CellUpdate {
        cell_id: cell_id.clone(),
        zomes,
        wasms,
    })
}

/// The installed coordinator zomes that are missing from a bundle's DNA.
fn removed_coordinators(installed: &DnaDef, bundle: &DnaDef) -> Vec<ZomeName> {
    installed
        .coordinator_zomes
        .iter()
        .filter(|(name, _)| !bundle.coordinator_zomes.iter().any(|(n, _)| n == name))
        .map(|(name, _)| name.clone())
        .collect()
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{RuntimeConfig, RuntimeNetworkConfig};
    use holochain::conductor::api::{AppInfo, AppRequest, AppResponse};
    use holochain::prelude::{
        AppBundleSource, AppManifest, CloneCellId, CreateCloneCellPayload, DisableCloneCellPayload,
        DisabledAppReason, DnaManifest, ExternIO, InstallAppPayload, Nonce256Bits, Timestamp,
        ZomeCallParams,
    };
    use sodoken::LockedArray;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use test_happ::{test_happ_bytes, ROLE_NAME, ZOME_NAME};
    use uuid::Uuid;

    const APP_ID: &str = "test-app";

    #[derive(Clone, Copy, PartialEq)]
    enum ZomeKind {
        Integrity,
        Coordinator,
    }

    /// The test hApp with the given clone limit, and with a custom section named
    /// `marker` appended to the wasm of every zome of the given kinds.
    fn test_happ(changed: &[ZomeKind], marker: &str, clone_limit: u32) -> Vec<u8> {
        let app = AppBundle::unpack(test_happ_bytes().as_slice())
            .unwrap()
            .into_inner();
        let AppManifest::V0(mut manifest) = app.manifest().clone();
        let role = &mut manifest.roles[0];
        role.dna.clone_limit = clone_limit;
        let dna_path = role.dna.path.clone().unwrap();

        let dna = DnaBundle::unpack(app.get_resource(&dna_path).unwrap().as_ref()).unwrap();
        let DnaManifest::V0(dna_manifest) = &dna.manifest().0;
        let mut changed_paths = Vec::new();
        if changed.contains(&ZomeKind::Integrity) {
            changed_paths.extend(dna_manifest.integrity.zomes.iter().map(|z| z.path.clone()));
        }
        if changed.contains(&ZomeKind::Coordinator) {
            changed_paths.extend(
                dna_manifest
                    .coordinator
                    .zomes
                    .iter()
                    .map(|z| z.path.clone()),
            );
        }

        let resources: Vec<_> = dna
            .get_all_resources()
            .into_iter()
            .map(|(path, bytes)| {
                let mut wasm = bytes.as_ref().to_vec();
                if changed_paths.contains(path) {
                    append_custom_section(&mut wasm, marker);
                }
                (path.clone(), wasm.into())
            })
            .collect();
        let dna = DnaBundle::new(dna.manifest().clone(), resources).unwrap();

        AppBundle::new(AppManifest::V0(manifest), [(dna_path, dna)])
            .unwrap()
            .pack()
            .unwrap()
            .to_vec()
    }

    /// Append a custom section to a wasm module, which changes its hash but not
    /// what it does.
    fn append_custom_section(wasm: &mut Vec<u8>, name: &str) {
        assert!(name.len() < 127);
        wasm.push(0); // custom section id
        wasm.push(name.len() as u8 + 1); // section size: the name's length byte and the name
        wasm.push(name.len() as u8);
        wasm.extend_from_slice(name.as_bytes());
    }

    async fn new_runtime(tmp_dir: &TempDir) -> Runtime {
        Runtime::new(
            Arc::new(Mutex::new(LockedArray::from(vec![0, 0, 0, 0]))),
            RuntimeConfig {
                data_root_path: tmp_dir.path().into(),
                network: RuntimeNetworkConfig::default(),
            },
        )
        .await
        .unwrap()
    }

    async fn install_enabled(runtime: &Runtime, happ: Vec<u8>) -> AppInfo {
        runtime
            .install_app(InstallAppPayload {
                source: AppBundleSource::Bytes(happ.into()),
                agent_key: None,
                installed_app_id: Some(APP_ID.into()),
                network_seed: Some(Uuid::new_v4().to_string()),
                roles_settings: Some(HashMap::new()),
                ignore_genesis_failure: false,
                restore_from_dht: false,
            })
            .await
            .unwrap();
        runtime.enable_app(APP_ID.into()).await.unwrap()
    }

    async fn create_clone(runtime: &Runtime, network_seed: &str) -> CellId {
        let response = runtime
            .handle_app_request(
                APP_ID.into(),
                AppRequest::CreateCloneCell(Box::new(CreateCloneCellPayload {
                    role_name: ROLE_NAME.into(),
                    modifiers: DnaModifiersOpt::none().with_network_seed(network_seed.into()),
                    membrane_proof: None,
                    name: None,
                    init_properties: None,
                })),
            )
            .await
            .unwrap();
        let AppResponse::CloneCellCreated(clone) = response else {
            panic!("expected CloneCellCreated, got {response:?}");
        };
        clone.cell_id
    }

    async fn app_info(runtime: &Runtime) -> AppInfo {
        runtime
            .list_apps()
            .await
            .unwrap()
            .into_iter()
            .find(|app| app.installed_app_id == APP_ID)
            .unwrap()
    }

    fn cell_ids(app: &AppInfo) -> Vec<CellId> {
        app.cell_info
            .values()
            .flatten()
            .filter_map(|cell| match cell {
                CellInfo::Provisioned(cell) => Some(cell.cell_id.clone()),
                CellInfo::Cloned(cell) => Some(cell.cell_id.clone()),
                CellInfo::Stem(_) => None,
            })
            .collect()
    }

    async fn dna_def(runtime: &Runtime, cell_id: &CellId) -> DnaDef {
        runtime
            .conductor
            .get_dna_definition(cell_id)
            .await
            .unwrap()
            .unwrap()
            .into_content()
    }

    /// The coordinator zomes a running cell executes, from the conductor's
    /// in-memory ribosome store rather than the database.
    fn running_coordinators(runtime: &Runtime, cell_id: &CellId) -> CoordinatorZomes {
        runtime
            .conductor
            .get_dna_def(cell_id)
            .unwrap()
            .into_content()
            .coordinator_zomes
    }

    async fn bundle_coordinators(happ: &[u8]) -> CoordinatorZomes {
        bundle_dna_files(happ).await.unwrap()[ROLE_NAME]
            .as_ref()
            .unwrap()
            .dna_def()
            .coordinator_zomes
            .clone()
    }

    /// Call the coordinator zome as an app client would.
    async fn call_get_test_entries(runtime: &Runtime, cell_id: &CellId) -> AppResponse {
        let mut nonce = [0; 32];
        nonce[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        let signed = runtime
            .sign_zome_call(ZomeCallParams {
                provenance: cell_id.agent_pubkey().clone(),
                cell_id: cell_id.clone(),
                zome_name: ZOME_NAME.into(),
                fn_name: "get_test_entries".into(),
                cap_secret: None,
                payload: ExternIO::encode(()).unwrap(),
                nonce: Nonce256Bits::from(nonce),
                expires_at: Timestamp(Timestamp::now().as_micros() + 60_000_000),
            })
            .await
            .unwrap();
        runtime
            .handle_app_request(APP_ID.into(), AppRequest::CallZome(Box::new(signed)))
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_concurrent_calls_update_once() {
        let tmp_dir = TempDir::new().unwrap();
        let runtime = new_runtime(&tmp_dir).await;
        let app = install_enabled(&runtime, test_happ_bytes()).await;
        let cell_id = cell_ids(&app)[0].clone();

        let happ = test_happ(&[ZomeKind::Coordinator], "v2", 0);
        // A second handle, as another window or task would hold.
        let other = runtime.clone();
        let (first, second) = tokio::join!(
            runtime.update_app_coordinators(APP_ID.into(), &happ),
            other.update_app_coordinators(APP_ID.into(), &happ),
        );

        // One call updates the app; the other, run after it, finds it up to date.
        let mut outcomes = [first.unwrap(), second.unwrap()];
        outcomes.sort_by_key(|o| matches!(o, CoordinatorUpdateOutcome::UpToDate));
        assert_eq!(
            outcomes,
            [
                CoordinatorUpdateOutcome::Updated {
                    cells: vec![cell_id.clone()],
                    restart: AppRestart::Restarted
                },
                CoordinatorUpdateOutcome::UpToDate,
            ]
        );
        assert_eq!(app_info(&runtime).await.status, AppStatus::Enabled);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_app_not_installed() {
        let tmp_dir = TempDir::new().unwrap();
        let runtime = new_runtime(&tmp_dir).await;

        let res = runtime
            .update_app_coordinators(APP_ID.into(), &test_happ_bytes())
            .await;

        assert!(
            matches!(&res, Err(RuntimeError::Conductor(e)) if matches!(**e, ConductorError::AppNotInstalled(_))),
            "expected AppNotInstalled, got {res:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_updates_changed_coordinators_and_restarts_enabled_app() {
        let tmp_dir = TempDir::new().unwrap();
        let runtime = new_runtime(&tmp_dir).await;
        let app = install_enabled(&runtime, test_happ_bytes()).await;
        let cell_id = cell_ids(&app)[0].clone();
        let before = dna_def(&runtime, &cell_id).await;

        let happ = test_happ(&[ZomeKind::Coordinator], "v2", 0);
        let outcome = runtime
            .update_app_coordinators(APP_ID.into(), &happ)
            .await
            .unwrap();

        assert_eq!(
            outcome,
            CoordinatorUpdateOutcome::Updated {
                cells: vec![cell_id.clone()],
                restart: AppRestart::Restarted
            }
        );
        let after = dna_def(&runtime, &cell_id).await;
        assert_ne!(after.coordinator_zomes, before.coordinator_zomes);
        assert_eq!(after.coordinator_zomes, bundle_coordinators(&happ).await);
        assert_eq!(after.integrity_zomes, before.integrity_zomes);
        assert_eq!(after.modifiers, before.modifiers);

        let app = app_info(&runtime).await;
        assert_eq!(app.status, AppStatus::Enabled);
        assert_eq!(cell_ids(&app), vec![cell_id.clone()]);
        assert!(matches!(
            call_get_test_entries(&runtime, &cell_id).await,
            AppResponse::ZomeCalled(_)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_same_coordinators_are_up_to_date() {
        let tmp_dir = TempDir::new().unwrap();
        let runtime = new_runtime(&tmp_dir).await;
        let app = install_enabled(&runtime, test_happ_bytes()).await;
        let cell_id = cell_ids(&app)[0].clone();
        let before = dna_def(&runtime, &cell_id).await;

        let outcome = runtime
            .update_app_coordinators(APP_ID.into(), &test_happ_bytes())
            .await
            .unwrap();

        assert_eq!(outcome, CoordinatorUpdateOutcome::UpToDate);
        assert_eq!(dna_def(&runtime, &cell_id).await, before);
        assert_eq!(app_info(&runtime).await.status, AppStatus::Enabled);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_leaves_app_untouched_when_integrity_differs() {
        let tmp_dir = TempDir::new().unwrap();
        let runtime = new_runtime(&tmp_dir).await;
        let app = install_enabled(&runtime, test_happ_bytes()).await;
        let cell_id = cell_ids(&app)[0].clone();
        let before = dna_def(&runtime, &cell_id).await;

        let happ = test_happ(&[ZomeKind::Integrity, ZomeKind::Coordinator], "v2", 0);
        let outcome = runtime
            .update_app_coordinators(APP_ID.into(), &happ)
            .await
            .unwrap();

        assert!(matches!(
            outcome,
            CoordinatorUpdateOutcome::Incompatible { .. }
        ));
        assert_eq!(dna_def(&runtime, &cell_id).await, before);
        let app = app_info(&runtime).await;
        assert_eq!(app.status, AppStatus::Enabled);
        assert_eq!(cell_ids(&app), vec![cell_id]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_updates_disabled_app_without_enabling_it() {
        let tmp_dir = TempDir::new().unwrap();
        let runtime = new_runtime(&tmp_dir).await;
        let app = install_enabled(&runtime, test_happ_bytes()).await;
        let cell_id = cell_ids(&app)[0].clone();
        runtime.disable_app(APP_ID.into()).await.unwrap();

        let happ = test_happ(&[ZomeKind::Coordinator], "v2", 0);
        let outcome = runtime
            .update_app_coordinators(APP_ID.into(), &happ)
            .await
            .unwrap();

        assert_eq!(
            outcome,
            CoordinatorUpdateOutcome::Updated {
                cells: vec![cell_id.clone()],
                restart: AppRestart::NotEnabled
            }
        );
        assert_eq!(
            dna_def(&runtime, &cell_id).await.coordinator_zomes,
            bundle_coordinators(&happ).await
        );
        assert_eq!(
            app_info(&runtime).await.status,
            AppStatus::Disabled(DisabledAppReason::User)
        );

        // Once enabled, the cell runs the new coordinators.
        runtime.enable_app(APP_ID.into()).await.unwrap();
        assert_eq!(
            running_coordinators(&runtime, &cell_id),
            bundle_coordinators(&happ).await
        );
        assert!(matches!(
            call_get_test_entries(&runtime, &cell_id).await,
            AppResponse::ZomeCalled(_)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_updates_every_clone_cell() {
        let tmp_dir = TempDir::new().unwrap();
        let runtime = new_runtime(&tmp_dir).await;
        install_enabled(&runtime, test_happ(&[], "", 1)).await;
        create_clone(&runtime, "clone").await;
        let cells = cell_ids(&app_info(&runtime).await);
        assert_eq!(cells.len(), 2);

        let happ = test_happ(&[ZomeKind::Coordinator], "v2", 1);
        let outcome = runtime
            .update_app_coordinators(APP_ID.into(), &happ)
            .await
            .unwrap();

        assert_eq!(
            outcome,
            CoordinatorUpdateOutcome::Updated {
                cells: cells.clone(),
                restart: AppRestart::Restarted
            }
        );
        assert_eq!(cell_ids(&app_info(&runtime).await), cells);
        let coordinators = bundle_coordinators(&happ).await;
        for cell_id in &cells {
            assert_eq!(
                dna_def(&runtime, cell_id).await.coordinator_zomes,
                coordinators
            );
            assert!(matches!(
                call_get_test_entries(&runtime, cell_id).await,
                AppResponse::ZomeCalled(_)
            ));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_updates_disabled_clone_cell() {
        let tmp_dir = TempDir::new().unwrap();
        let runtime = new_runtime(&tmp_dir).await;
        install_enabled(&runtime, test_happ(&[], "", 1)).await;
        let clone_id = create_clone(&runtime, "clone").await;
        runtime
            .handle_app_request(
                APP_ID.into(),
                AppRequest::DisableCloneCell(Box::new(DisableCloneCellPayload {
                    clone_cell_id: CloneCellId::DnaHash(clone_id.dna_hash().clone()),
                })),
            )
            .await
            .unwrap();

        let happ = test_happ(&[ZomeKind::Coordinator], "v2", 1);
        let outcome = runtime
            .update_app_coordinators(APP_ID.into(), &happ)
            .await
            .unwrap();

        assert!(matches!(outcome, CoordinatorUpdateOutcome::Updated { .. }));
        let coordinators = bundle_coordinators(&happ).await;
        assert_eq!(
            dna_def(&runtime, &clone_id).await.coordinator_zomes,
            coordinators
        );

        // Once enabled again, the clone cell runs the new coordinators.
        runtime
            .handle_app_request(
                APP_ID.into(),
                AppRequest::EnableCloneCell(Box::new(DisableCloneCellPayload {
                    clone_cell_id: CloneCellId::DnaHash(clone_id.dna_hash().clone()),
                })),
            )
            .await
            .unwrap();
        assert_eq!(running_coordinators(&runtime, &clone_id), coordinators);
        assert!(matches!(
            call_get_test_entries(&runtime, &clone_id).await,
            AppResponse::ZomeCalled(_)
        ));
    }
}
