use std::collections::{BTreeMap, BTreeSet};
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use color_eyre::eyre::{Result, WrapErr};
use futures::AsyncReadExt;
use futures::future::join_all;
use k8s_openapi::api::core::v1::{Namespace, Node, PersistentVolumeClaim, Pod};
use k8s_openapi::api::storage::v1::StorageClass;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::Client;
use kube::api::{Api, DeleteParams, ListParams, LogParams, PostParams};
use kube::core::{ApiResource, DynamicObject, GroupVersionKind, Request};
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::console::{LoginDetector, printable};
use crate::error::VmError;
use crate::spec::{CONSOLE_CONTAINER, RUN_LABEL, VmSpec};

/// How often cluster state is polled while waiting on it.
const POLL: Duration = Duration::from_secs(2);

/// A kubernetes client scoped to the namespace the VMs live in, with the
/// KubeVirt calls the stress test needs.
#[derive(Clone)]
pub struct Cluster {
    client: Client,
    namespace: String,
    vm: ApiResource,
    vmi: ApiResource,
    migration: ApiResource,
    attempted: Arc<Attempted>,
}

/// Who decides which node a live migration lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MigrationTarget {
    /// A random schedulable node other than the one the vm is on, so every
    /// node gets its turn.
    Random,
    /// Whichever node the kubernetes scheduler prefers.
    Scheduler,
}

/// The object that takes a snapshot of a whole vm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SnapshotApi {
    /// Harvester's own `VirtualMachineBackup` of type snapshot, what its ui
    /// uses.
    Harvester,
    /// KubeVirt's `VirtualMachineSnapshot`.
    Kubevirt,
}

impl SnapshotApi {
    const BOTH: [SnapshotApi; 2] = [SnapshotApi::Harvester, SnapshotApi::Kubevirt];

    fn gvk(self) -> GroupVersionKind {
        match self {
            SnapshotApi::Harvester => {
                GroupVersionKind::gvk("harvesterhci.io", "v1beta1", "VirtualMachineBackup")
            }
            SnapshotApi::Kubevirt => {
                GroupVersionKind::gvk("snapshot.kubevirt.io", "v1beta1", "VirtualMachineSnapshot")
            }
        }
    }

    fn resource(self) -> ApiResource {
        ApiResource::from_gvk(&self.gvk())
    }

    /// The `spec` that asks for a snapshot of the vm `vm`.
    fn spec(self, vm: &str) -> Value {
        let mut spec = json!({
            "source": { "apiGroup": "kubevirt.io", "kind": "VirtualMachine", "name": vm },
        });
        if self == SnapshotApi::Harvester {
            spec["type"] = json!("snapshot");
        }
        spec
    }
}

/// Whether vms can be snapshotted on this cluster, and how.
#[derive(Debug, PartialEq, Eq)]
pub enum SnapshotSupport {
    Available {
        api: SnapshotApi,
        /// The `VolumeSnapshotClass` that matches the root disk's storage class.
        class: String,
        driver: String,
    },
    /// Why not, ie no `VolumeSnapshotClass` for the csi driver.
    Unavailable(String),
}

/// How a snapshot is coming along.
#[derive(Debug, PartialEq, Eq)]
enum SnapshotState {
    Ready,
    Failed(String),
    Pending,
}

/// How a [`Cluster::migrate`] went.
#[derive(Debug, PartialEq, Eq)]
pub enum Migration {
    /// The vm now runs on a different node.
    Moved { from: String, to: String },
    /// Migrating wasn't possible, which isn't a failure.
    Skipped(&'static str),
}

impl Cluster {
    /// Build a client from the usual kubeconfig/in-cluster inference and make
    /// sure the apiserver actually answers before any VMs are attempted.
    ///
    /// # Errors
    /// Fails if no client config can be inferred or the apiserver is
    /// unreachable.
    pub async fn connect(namespace: &str) -> Result<Self> {
        let client = Client::try_default()
            .await
            .wrap_err("unable to infer kubernetes client config, is KUBECONFIG set?")?;
        let version = client
            .apiserver_version()
            .await
            .wrap_err("kubernetes apiserver did not answer a version request")?;
        info!(server = %version.git_version, namespace, "connected to cluster");
        ensure_namespace(&client, namespace).await?;

        Ok(Self {
            client,
            namespace: namespace.to_owned(),
            vm: ApiResource::from_gvk(&GroupVersionKind::gvk(
                "kubevirt.io",
                "v1",
                "VirtualMachine",
            )),
            vmi: ApiResource::from_gvk(&GroupVersionKind::gvk(
                "kubevirt.io",
                "v1",
                "VirtualMachineInstance",
            )),
            migration: ApiResource::from_gvk(&GroupVersionKind::gvk(
                "kubevirt.io",
                "v1",
                "VirtualMachineInstanceMigration",
            )),
            attempted: Arc::default(),
        })
    }

    /// The namespace VMs are created in.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    fn dynamic(&self, resource: &ApiResource) -> Api<DynamicObject> {
        Api::namespaced_with(self.client.clone(), &self.namespace, resource)
    }

    /// Create the `VirtualMachine` `name` described by `manifest`.
    ///
    /// # Errors
    /// Fails if the manifest isn't a kubernetes object or the apiserver
    /// rejects it.
    pub async fn create_vm(&self, name: &str, manifest: Value) -> Result<(), VmError> {
        // Noted before the request goes out, a cancelled request may still
        // have created the VM.
        self.attempted.insert(name);
        let vm: DynamicObject = serde_json::from_value(manifest)?;
        self.dynamic(&self.vm)
            .create(&PostParams::default(), &vm)
            .await?;
        Ok(())
    }

    /// Wait for the VM `name` to have a running instance and return that
    /// instance's uid. An instance with the uid `previous` is ignored so a
    /// restart waits for the replacement instead of the one being torn down.
    ///
    /// # Errors
    /// Fails on api errors or if the (new) instance enters the `Failed` phase.
    pub async fn wait_running(
        &self,
        name: &str,
        previous: Option<&str>,
    ) -> Result<String, VmError> {
        let vmis = self.dynamic(&self.vmi);
        loop {
            let vmi = vmis.get_opt(name).await?;
            match vmi.as_ref().and_then(instance_state) {
                Some((uid, _)) if Some(uid) == previous => {}
                Some((_, "Failed")) => {
                    let detail = vmi.as_ref().map(failure_detail).unwrap_or_default();
                    return Err(VmError::VmiFailed(detail));
                }
                Some((uid, "Running")) => return Ok(uid.to_owned()),
                _ => {}
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Wait until the guest console of the instance `uid` of the VM `name`
    /// shows a login prompt, following the serial console log of its
    /// virt-launcher pod.
    ///
    /// # Errors
    /// Fails if the instance goes to `Failed` while waiting, nothing else
    /// would ever bring it back. The log or pod not being ready yet is
    /// retried so callers must still bound this with a timeout.
    pub async fn wait_login(&self, name: &str, uid: &str) -> Result<(), VmError> {
        tokio::select! {
            seen = self.follow_until_login(uid) => seen,
            failed = self.watch_for_failure(name, uid) => Err(failed),
        }
    }

    /// Resolves with why, once the instance `uid` of the VM `name` is `Failed`.
    async fn watch_for_failure(&self, name: &str, uid: &str) -> VmError {
        let vmis = self.dynamic(&self.vmi);
        loop {
            // An api hiccup here must not fail a VM, the next poll tries again.
            if let Ok(Some(vmi)) = vmis.get_opt(name).await
                && instance_state(&vmi) == Some((uid, "Failed"))
            {
                return VmError::VmiFailed(failure_detail(&vmi));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn follow_until_login(&self, uid: &str) -> Result<(), VmError> {
        loop {
            match self.follow_console(uid).await {
                Ok(true) => return Ok(()),
                Ok(false) => debug!(uid, "console log ended before a login prompt, retrying"),
                Err(error) => debug!(uid, %error, "console log not readable yet, retrying"),
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// One pass over the console log, true if a login prompt showed up.
    async fn follow_console(&self, uid: &str) -> Result<bool, VmError> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let launchers = pods
            .list(&ListParams::default().labels(&format!("kubevirt.io/created-by={uid}")))
            .await?;
        let Some(pod) = launchers
            .items
            .into_iter()
            .find_map(|pod| pod.metadata.name)
        else {
            return Ok(false);
        };

        let params = LogParams {
            container: Some(CONSOLE_CONTAINER.to_owned()),
            follow: true,
            ..LogParams::default()
        };
        let mut log = pin!(pods.log_stream(&pod, &params).await?);
        let mut detector = LoginDetector::default();
        let mut chunk = [0u8; 4096];
        loop {
            let read = match log.read(&mut chunk).await? {
                0 => return Ok(false),
                read => read,
            };
            debug!(
                target: "hvmstress::console",
                text = %printable(&chunk[..read]).trim_end(),
                "console output"
            );
            if detector.push(&chunk[..read]) {
                debug!(uid, "saw login prompt");
                return Ok(true);
            }
        }
    }

    /// Live migrate the running instance of the VM `name` to another node, if
    /// that is possible. Waits for the migration to finish so callers must
    /// bound this with a timeout.
    ///
    /// With [`MigrationTarget::Random`] the node it moves to is chosen from
    /// `entropy` out of the schedulable nodes other than the one it is on, and
    /// the migration is pinned to it. If the nodes can't be listed the
    /// scheduler chooses instead.
    ///
    /// # Errors
    /// Fails on api errors, if the vm has no instance, or if KubeVirt reports
    /// the migration as failed.
    pub async fn migrate(
        &self,
        name: &str,
        run: &str,
        mode: MigrationTarget,
        entropy: u64,
    ) -> Result<Migration, VmError> {
        let vmis = self.dynamic(&self.vmi);
        let vmi = vmis.get_opt(name).await?.ok_or(VmError::NoInstance)?;
        let nodes = self.schedulable_nodes().await?;
        // Callers are meant to check `can_migrate` first, but nodes come and
        // go so this has to hold up on its own.
        if let Some(why) = migration_blocker(&vmi, nodes.as_deref()) {
            return Ok(Migration::Skipped(why));
        }
        let from = node_name(&vmi).unwrap_or_default().to_owned();
        let pinned = match (mode, &nodes) {
            (MigrationTarget::Random, Some(nodes)) => match choose_target(nodes, &from, entropy) {
                Some(target) => Some(target),
                None => return Ok(Migration::Skipped("there is no other node to move to")),
            },
            _ => None,
        };
        if let Some(target) = pinned {
            info!(%from, to = %target.name, "migrating to a node chosen at random");
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let migrations = self.dynamic(&self.migration);
        let migration = migration_object(
            &self.migration,
            &self.namespace,
            name,
            run,
            stamp,
            pinned.map(|target| target.hostname.as_str()),
        );
        let migration = migrations
            .create(&PostParams::default(), &migration)
            .await?
            .metadata
            .name
            .unwrap_or_default();

        loop {
            let current = migrations.get(&migration).await?;
            match migration_phase(&current) {
                Some("Succeeded") => break,
                Some("Failed") => {
                    let reason = self.failure_reason(name).await;
                    return Err(VmError::MigrationFailed(match pinned {
                        Some(target) => format!("moving to {}: {reason}", target.name),
                        None => reason,
                    }));
                }
                _ => tokio::time::sleep(POLL).await,
            }
        }

        let vmi = vmis.get_opt(name).await?.ok_or(VmError::NoInstance)?;
        let to = node_name(&vmi).unwrap_or_default().to_owned();
        Ok(Migration::Moved { from, to })
    }

    /// Whether the vm `name` could be live migrated right now, which needs it
    /// to be migratable and another schedulable node to land on. Asked every
    /// time an action is picked since nodes come and go. Not being able to
    /// tell counts as no so a flaky api never turns into a failed migration.
    pub async fn can_migrate(&self, name: &str) -> bool {
        let blocker = async {
            let vmi = self.dynamic(&self.vmi).get_opt(name).await?;
            let nodes = self.schedulable_nodes().await?;
            Ok::<_, VmError>(match vmi {
                Some(vmi) => migration_blocker(&vmi, nodes.as_deref()),
                None => Some("the vm has no instance"),
            })
        };
        match blocker.await {
            Ok(None) => true,
            Ok(Some(why)) => {
                warn!("cannot migrate vm {name} at this time, {why}");
                false
            }
            Err(error) => {
                warn!(vm = name, %error, "unable to tell if the vm can migrate, assuming not");
                false
            }
        }
    }

    /// The nodes that could run a vm, `None` if the nodes can't be listed.
    async fn schedulable_nodes(&self) -> Result<Option<Vec<Candidate>>, VmError> {
        let nodes: Api<Node> = Api::all(self.client.clone());
        match nodes.list(&ListParams::default()).await {
            Ok(nodes) => Ok(Some(candidates(&nodes.items))),
            // Without permission to list nodes there is nothing to choose
            // from, so leave it to KubeVirt.
            Err(kube::Error::Api(status)) if status.code == 403 => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Why KubeVirt says the last migration of the vm `name` failed.
    async fn failure_reason(&self, name: &str) -> String {
        self.dynamic(&self.vmi)
            .get_opt(name)
            .await
            .ok()
            .flatten()
            .and_then(|vmi| {
                vmi.data["status"]["migrationState"]["failureReason"]
                    .as_str()
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "no reason was reported".to_owned())
    }

    /// Work out if vms can be snapshotted, which needs the csi driver behind
    /// the storage class `storage_class` to have a `VolumeSnapshotClass`, and
    /// one of the objects that snapshot a whole vm to be there. `wanted` makes
    /// it only consider that object.
    pub async fn detect_snapshots(
        &self,
        storage_class: &str,
        wanted: Option<SnapshotApi>,
    ) -> SnapshotSupport {
        match self.find_snapshots(storage_class, wanted).await {
            Ok((api, class, driver)) => SnapshotSupport::Available { api, class, driver },
            Err(why) => SnapshotSupport::Unavailable(why),
        }
    }

    async fn find_snapshots(
        &self,
        storage_class: &str,
        wanted: Option<SnapshotApi>,
    ) -> Result<(SnapshotApi, String, String), String> {
        let storage_classes: Api<StorageClass> = Api::all(self.client.clone());
        let provisioner = storage_classes
            .get_opt(storage_class)
            .await
            .map_err(|error| format!("unable to read storage class {storage_class}: {error}"))?
            .ok_or_else(|| format!("storage class {storage_class} doesn't exist"))?
            .provisioner;

        let (class, driver) = pick_snapshot_class(&self.volume_snapshot_classes().await?, &provisioner)
            .ok_or_else(|| {
                format!(
                    "no VolumeSnapshotClass has the driver {provisioner} that storage class {storage_class} provisions with"
                )
            })?;

        let api = self.snapshot_api(wanted).await?;
        if api == SnapshotApi::Harvester {
            self.check_harvester_csi_config(&provisioner).await?;
        }
        Ok((api, class, driver))
    }

    async fn volume_snapshot_classes(&self) -> Result<Vec<DynamicObject>, String> {
        let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
            "snapshot.storage.k8s.io",
            "v1",
            "VolumeSnapshotClass",
        ));
        let classes: Api<DynamicObject> = Api::all_with(self.client.clone(), &resource);
        match classes.list(&ListParams::default()).await {
            Ok(list) => Ok(list.items),
            Err(kube::Error::Api(status)) if status.code == 404 => Err(
                "the VolumeSnapshotClass CRD isn't installed, nothing can take CSI snapshots"
                    .to_owned(),
            ),
            Err(kube::Error::Api(status)) if status.code == 403 => {
                Err("not allowed to list VolumeSnapshotClasses".to_owned())
            }
            Err(error) => Err(format!("unable to list VolumeSnapshotClasses: {error}")),
        }
    }

    /// The first of the objects that snapshot a vm that the cluster serves.
    async fn snapshot_api(&self, wanted: Option<SnapshotApi>) -> Result<SnapshotApi, String> {
        let considered = wanted.map_or_else(|| SnapshotApi::BOTH.to_vec(), |only| vec![only]);
        for api in &considered {
            match self
                .snapshot_objects(*api)
                .list(&ListParams::default().limit(1))
                .await
            {
                Ok(_) => return Ok(*api),
                Err(error) => debug!(?api, %error, "can't use this object to snapshot vms"),
            }
        }
        Err(format!(
            "none of {considered:?} are served by the cluster or usable with this account"
        ))
    }

    /// Harvester only snapshots vms on a third party csi driver once its
    /// `csi-driver-config` setting says which `VolumeSnapshotClass` to use.
    /// A setting that can't be read or understood doesn't count against it.
    async fn check_harvester_csi_config(&self, provisioner: &str) -> Result<(), String> {
        let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
            "harvesterhci.io",
            "v1beta1",
            "Setting",
        ));
        let settings: Api<DynamicObject> = Api::all_with(self.client.clone(), &resource);
        let Ok(Some(setting)) = settings.get_opt("csi-driver-config").await else {
            return Ok(());
        };
        check_csi_driver_config(&setting, provisioner)
    }

    fn snapshot_objects(&self, api: SnapshotApi) -> Api<DynamicObject> {
        Api::namespaced_with(self.client.clone(), &self.namespace, &api.resource())
    }

    /// Snapshot the vm `vm` and wait until the snapshot is ready to use,
    /// returns its name. Callers must bound this with a timeout.
    ///
    /// # Errors
    /// Fails on api errors or if the snapshot is reported as failed.
    pub async fn snapshot(&self, vm: &str, run: &str, api: SnapshotApi) -> Result<String, VmError> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let name = format!("{vm}-s{stamp:x}");
        let mut snapshot = DynamicObject::new(&name, &api.resource())
            .within(&self.namespace)
            .data(json!({ "spec": api.spec(vm) }));
        snapshot.metadata.labels = Some(run_labels(run));

        let snapshots = self.snapshot_objects(api);
        snapshots.create(&PostParams::default(), &snapshot).await?;
        loop {
            match snapshot_state(&snapshots.get(&name).await?) {
                SnapshotState::Ready => return Ok(name),
                SnapshotState::Failed(why) => return Err(VmError::SnapshotFailed(why)),
                SnapshotState::Pending => tokio::time::sleep(POLL).await,
            }
        }
    }

    /// Delete the snapshot `name`, already gone is fine.
    ///
    /// # Errors
    /// Fails on api errors other than not found.
    pub async fn delete_snapshot(&self, api: SnapshotApi, name: &str) -> Result<(), VmError> {
        ignore_missing(
            self.snapshot_objects(api)
                .delete(name, &DeleteParams::default())
                .await
                .map(drop),
        )
    }

    /// Delete the snapshots of the run `run` except the ones of the vms in
    /// `keep`, best effort since they are only clutter. Both kinds of
    /// snapshot are looked for since only one is used but not which here.
    async fn delete_snapshots(&self, run: &str, keep: &[String]) {
        let params = DeleteParams::default();
        for api in SnapshotApi::BOTH {
            let snapshots = self.snapshot_objects(api);
            let Ok(listed) = snapshots
                .list(&ListParams::default().labels(&format!("{RUN_LABEL}={run}")))
                .await
            else {
                continue;
            };
            let doomed: Vec<String> = listed
                .items
                .into_iter()
                .filter(|snapshot| {
                    let vm = snapshot.data["spec"]["source"]["name"]
                        .as_str()
                        .unwrap_or_default();
                    !keep.iter().any(|kept| kept == vm)
                })
                .filter_map(|snapshot| snapshot.metadata.name)
                .collect();
            join_all(doomed.iter().map(|name| snapshots.delete(name, &params)))
                .await
                .into_iter()
                .filter_map(Result::err)
                .for_each(|error| debug!(?api, %error, "unable to delete a snapshot"));
        }
    }

    /// Delete the migrations of the run `run` except the ones for the vms in
    /// `keep`, best effort since they are only clutter.
    async fn delete_migrations(&self, run: &str, keep: &[String]) {
        let migrations = self.dynamic(&self.migration);
        let listed = match migrations
            .list(&ListParams::default().labels(&format!("{RUN_LABEL}={run}")))
            .await
        {
            Ok(listed) => listed.items,
            Err(error) => {
                warn!(%error, "unable to list the migrations of the run");
                return;
            }
        };
        let params = DeleteParams::default();
        let doomed: Vec<String> = listed
            .into_iter()
            .filter(|migration| {
                let vm = migration.data["spec"]["vmiName"]
                    .as_str()
                    .unwrap_or_default();
                !keep.iter().any(|kept| kept == vm)
            })
            .filter_map(|migration| migration.metadata.name)
            .collect();

        join_all(doomed.iter().map(|name| migrations.delete(name, &params)))
            .await
            .into_iter()
            .filter_map(Result::err)
            .for_each(|error| debug!(%error, "unable to delete a migration"));
    }

    /// Ask KubeVirt to restart the VM `name`.
    ///
    /// # Errors
    /// Fails if the restart request can't be built or the apiserver refuses it.
    pub async fn restart(&self, name: &str) -> Result<(), VmError> {
        self.vm_action("restart", name).await
    }

    /// Ask KubeVirt to start the VM `name`. VMs are made with the `Manual` run
    /// strategy, which leaves them stopped until this is asked.
    ///
    /// # Errors
    /// Fails if the start request can't be built or the apiserver refuses it.
    pub async fn start(&self, name: &str) -> Result<(), VmError> {
        self.vm_action("start", name).await
    }

    async fn vm_action(&self, action: &str, name: &str) -> Result<(), VmError> {
        let request = Request::new(subresources_path(&self.namespace))
            .replace_subresource(action, name, &PostParams::default(), b"{}".to_vec())
            .map_err(kube::Error::BuildRequest)?;
        self.client.request_text(request).await?;
        Ok(())
    }

    /// Delete the VM `name` and its root disk, already gone is fine.
    ///
    /// # Errors
    /// Fails on api errors other than not found.
    pub async fn delete_vm(&self, name: &str) -> Result<(), VmError> {
        let params = DeleteParams::default();
        ignore_missing(self.dynamic(&self.vm).delete(name, &params).await.map(drop))?;

        let claims: Api<PersistentVolumeClaim> =
            Api::namespaced(self.client.clone(), &self.namespace);
        ignore_missing(
            claims
                .delete(&VmSpec::root_claim(name), &params)
                .await
                .map(drop),
        )
    }

    /// Delete every VM of the run `run` except those named in `keep`.
    ///
    /// The VMs come from both the run label and every VM this process tried
    /// to create, so a failed list call or a create that was cancelled before
    /// the label could be read back can't leave one behind. Failures are
    /// logged and skipped, returns how many VMs were deleted and how many
    /// could not be.
    pub async fn sweep(&self, run: &str, keep: &[String]) -> Sweep {
        let labelled = match self
            .dynamic(&self.vm)
            .list(&ListParams::default().labels(&format!("{RUN_LABEL}={run}")))
            .await
        {
            Ok(list) => list
                .items
                .into_iter()
                .filter_map(|vm| vm.metadata.name)
                .collect(),
            Err(error) => {
                warn!(%error, "unable to list the vms of the run, only deleting the ones created by this process");
                Vec::new()
            }
        };
        let doomed: BTreeSet<String> = labelled
            .into_iter()
            .chain(self.attempted.names())
            .filter(|name| !keep.contains(name))
            .collect();

        let results = join_all(
            doomed
                .iter()
                .map(|name| async move { (name, self.delete_vm(name).await) }),
        )
        .await;

        self.delete_migrations(run, keep).await;
        self.delete_snapshots(run, keep).await;

        results
            .into_iter()
            .fold(Sweep::default(), |mut sweep, (name, result)| {
                match result {
                    Ok(()) => sweep.deleted += 1,
                    Err(error) => {
                        warn!(%name, %error, "unable to delete vm");
                        sweep.failed += 1;
                    }
                }
                sweep
            })
    }
}

/// How a [`Cluster::sweep`] went.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Sweep {
    pub deleted: usize,
    pub failed: usize,
}

/// Names of VMs creation was attempted for, kept so cleanup doesn't depend on
/// the cluster being able to answer a label query.
#[derive(Debug, Default)]
struct Attempted(Mutex<BTreeSet<String>>);

impl Attempted {
    fn insert(&self, name: &str) {
        // A poisoned set is still a perfectly good set of names.
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned());
    }

    fn names(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }
}

/// Make sure the namespace `name` exists, creating it if it is missing.
async fn ensure_namespace(client: &Client, name: &str) -> Result<()> {
    let namespaces: Api<Namespace> = Api::all(client.clone());
    match namespaces.get_opt(name).await {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {}
        // Without cluster wide access the check isn't possible, assume the
        // namespace is there and let creating the first vm say otherwise.
        Err(kube::Error::Api(status)) if status.code == 403 => {
            debug!(
                name,
                "not allowed to look up namespaces, assuming it exists"
            );
            return Ok(());
        }
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("unable to look up namespace {name}"));
        }
    }

    match namespaces
        .create(&PostParams::default(), &namespace_manifest(name))
        .await
    {
        Ok(_) => info!(namespace = name, "created namespace"),
        // Something else made it between the lookup and the create.
        Err(kube::Error::Api(status)) if status.code == 409 => {}
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("unable to create namespace {name}"));
        }
    }
    Ok(())
}

fn namespace_manifest(name: &str) -> Namespace {
    Namespace {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            labels: Some(BTreeMap::from([(
                "app.kubernetes.io/managed-by".to_owned(),
                "hvmstress".to_owned(),
            )])),
            ..ObjectMeta::default()
        },
        ..Namespace::default()
    }
}

/// Whether KubeVirt says the instance can be live migrated.
fn live_migratable(vmi: &DynamicObject) -> bool {
    vmi.data["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|condition| condition["type"] == "LiveMigratable" && condition["status"] == "True")
}

/// What KubeVirt recorded about an instance that ended up `Failed`: the node
/// it was on, the phases it went through to get there, and every condition
/// that isn't true along with why. Failed is all the phase says by itself.
fn failure_detail(vmi: &DynamicObject) -> String {
    let status = &vmi.data["status"];
    let mut parts = Vec::new();

    parts.push(format!(
        "node {}",
        node_name(vmi).unwrap_or("never assigned")
    ));

    let mut transitions: Vec<(&str, &str)> = status["phaseTransitionTimestamps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            Some((
                t["phaseTransitionTimestamp"].as_str()?,
                t["phase"].as_str()?,
            ))
        })
        .collect();
    // RFC 3339 timestamps in one zone sort as text.
    transitions.sort_unstable();
    if !transitions.is_empty() {
        let phases: Vec<&str> = transitions.iter().map(|(_, phase)| *phase).collect();
        parts.push(format!("phases {}", phases.join(" > ")));
    }

    for condition in status["conditions"].as_array().into_iter().flatten() {
        if condition["status"] == "True" {
            continue;
        }
        let text: Vec<&str> = ["reason", "message"]
            .iter()
            .filter_map(|key| condition[*key].as_str())
            .filter(|text| !text.is_empty())
            .collect();
        parts.push(format!(
            "{}={}: {}",
            condition["type"].as_str().unwrap_or("?"),
            condition["status"].as_str().unwrap_or("?"),
            if text.is_empty() {
                "no reason given".to_owned()
            } else {
                text.join(", ")
            }
        ));
    }

    if let Some(reason) = status["reason"].as_str() {
        parts.push(format!("reason {reason}"));
    }
    parts.join("; ")
}

fn node_name(vmi: &DynamicObject) -> Option<&str> {
    vmi.data["status"]["nodeName"].as_str()
}

/// Where the lifecycle requests (start, restart) of the VMs in `namespace` go.
fn subresources_path(namespace: &str) -> String {
    format!("/apis/subresources.kubevirt.io/v1/namespaces/{namespace}/virtualmachines")
}

/// Why the instance `vmi` can't be live migrated, `None` if it can. `nodes`
/// is `None` when they couldn't be listed, KubeVirt then has the final say.
/// The target pod must land somewhere other than the node the vm is on, so
/// that is what has to be there.
fn migration_blocker(vmi: &DynamicObject, nodes: Option<&[Candidate]>) -> Option<&'static str> {
    if !live_migratable(vmi) {
        return Some("the vm is not live migratable");
    }
    let from = node_name(vmi).unwrap_or_default();
    let somewhere_else = nodes.is_none_or(|nodes| nodes.iter().any(|node| node.name != from));
    (!somewhere_else).then_some("no available nodes for migration")
}

fn migration_phase(migration: &DynamicObject) -> Option<&str> {
    migration.data["status"]["phase"].as_str()
}

/// The label KubeVirt keeps `true` on the nodes it can run vms on, vm pods
/// select on it so a node without it can't take one.
const KUBEVIRT_SCHEDULABLE_LABEL: &str = "kubevirt.io/schedulable";

/// Whether a node is up, accepting pods, and one KubeVirt can run vms on.
fn schedulable(node: &Node) -> bool {
    let runs_vms = node
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(KUBEVIRT_SCHEDULABLE_LABEL))
        .is_some_and(|value| value == "true");
    let cordoned = node
        .spec
        .as_ref()
        .and_then(|spec| spec.unschedulable)
        .unwrap_or(false);
    let ready = node
        .status
        .as_ref()
        .and_then(|status| status.conditions.as_ref())
        .is_some_and(|conditions| {
            conditions
                .iter()
                .any(|condition| condition.type_ == "Ready" && condition.status == "True")
        });
    ready && !cordoned && runs_vms
}

/// The labels that tie something the run made to the run.
fn run_labels(run: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "app.kubernetes.io/managed-by".to_owned(),
            "hvmstress".to_owned(),
        ),
        (RUN_LABEL.to_owned(), run.to_owned()),
    ])
}

const DEFAULT_SNAPSHOT_CLASS_ANNOTATION: &str = "snapshot.storage.kubernetes.io/is-default-class";

/// The `VolumeSnapshotClass` to use for a csi driver called `provisioner`, as
/// its name and driver. The default one if there are several, otherwise the
/// first by name.
fn pick_snapshot_class(classes: &[DynamicObject], provisioner: &str) -> Option<(String, String)> {
    let mut matching: Vec<(bool, String)> = classes
        .iter()
        .filter(|class| class.data["driver"].as_str() == Some(provisioner))
        .filter_map(|class| {
            let default = class
                .metadata
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get(DEFAULT_SNAPSHOT_CLASS_ANNOTATION))
                .is_some_and(|value| value == "true");
            Some((!default, class.metadata.name.clone()?))
        })
        .collect();
    matching.sort();
    matching
        .into_iter()
        .next()
        .map(|(_, name)| (name, provisioner.to_owned()))
}

/// Harvester's `csi-driver-config` setting is json that maps a csi driver to
/// the `VolumeSnapshotClass` to snapshot it with. Fine unless it can be read
/// and has no entry for `provisioner`.
fn check_csi_driver_config(setting: &DynamicObject, provisioner: &str) -> Result<(), String> {
    let configured = ["value", "default"]
        .into_iter()
        .filter_map(|field| setting.data[field].as_str())
        .find(|text| !text.is_empty());
    let Some(Ok(config)) = configured.map(serde_json::from_str::<Value>) else {
        return Ok(());
    };
    match config[provisioner]["volumeSnapshotClassName"].as_str() {
        Some(_) => Ok(()),
        None => Err(format!(
            "harvester's csi-driver-config setting has no volumeSnapshotClassName for {provisioner}"
        )),
    }
}

fn snapshot_state(snapshot: &DynamicObject) -> SnapshotState {
    let status = &snapshot.data["status"];
    if status["readyToUse"] == true {
        SnapshotState::Ready
    } else if status["phase"] == "Failed" {
        SnapshotState::Failed(
            status["error"]["message"]
                .as_str()
                .unwrap_or("no reason was reported")
                .to_owned(),
        )
    } else {
        SnapshotState::Pending
    }
}

const HOSTNAME_LABEL: &str = "kubernetes.io/hostname";

/// A node a vm could be migrated to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    name: String,
    /// What the node's `kubernetes.io/hostname` label says, which is what a
    /// node selector has to match and isn't always the same as its name.
    hostname: String,
}

/// The nodes that are up and accepting pods, sorted by name so a choice made
/// from them can be repeated.
fn candidates(nodes: &[Node]) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = nodes
        .iter()
        .filter(|node| schedulable(node))
        .filter_map(|node| {
            let name = node.metadata.name.clone()?;
            let hostname = node
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(HOSTNAME_LABEL))
                .cloned()
                .unwrap_or_else(|| name.clone());
            Some(Candidate { name, hostname })
        })
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Pick one of `nodes` other than `source`, `entropy` decides which. `None` if
/// there is no other node.
fn choose_target<'a>(nodes: &'a [Candidate], source: &str, entropy: u64) -> Option<&'a Candidate> {
    let others: Vec<&Candidate> = nodes.iter().filter(|node| node.name != source).collect();
    let picked = entropy.checked_rem(u64::try_from(others.len()).ok()?)?;
    others.get(usize::try_from(picked).ok()?).copied()
}

/// A request to migrate the vm instance `vm`, labelled so the run can clean it
/// up, and pinned to the node with the hostname `target` if there is one.
fn migration_object(
    resource: &ApiResource,
    namespace: &str,
    vm: &str,
    run: &str,
    stamp: u128,
    target: Option<&str>,
) -> DynamicObject {
    let mut spec = json!({ "vmiName": vm });
    if let Some(hostname) = target {
        spec["addedNodeSelector"] = json!({ HOSTNAME_LABEL: hostname });
    }
    let mut migration = DynamicObject::new(&format!("{vm}-{stamp:x}"), resource)
        .within(namespace)
        .data(json!({ "spec": spec }));
    migration.metadata.labels = Some(run_labels(run));
    migration
}

/// The uid and phase of a `VirtualMachineInstance`.
fn instance_state(vmi: &DynamicObject) -> Option<(&str, &str)> {
    Some((
        vmi.metadata.uid.as_deref()?,
        vmi.data["status"]["phase"].as_str()?,
    ))
}

fn ignore_missing(result: Result<(), kube::Error>) -> Result<(), VmError> {
    match result {
        Err(kube::Error::Api(status)) if status.code == 404 => Ok(()),
        other => other.map_err(VmError::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kube::Resource;
    use serde_json::json;

    fn instance(uid: &str, phase: Option<&str>) -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "kubevirt.io/v1",
            "kind": "VirtualMachineInstance",
            "metadata": { "name": "vm", "uid": uid },
            "status": phase.map(|phase| json!({ "phase": phase })),
        }))
        .expect("instance json must be a valid object")
    }

    fn instance_with(status: serde_json::Value) -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "kubevirt.io/v1",
            "kind": "VirtualMachineInstance",
            "metadata": { "name": "vm", "uid": "u-1" },
            "status": status,
        }))
        .expect("instance json must be a valid object")
    }

    #[test]
    fn only_a_true_live_migratable_condition_counts() {
        let condition = |status| {
            instance_with(json!({
                "conditions": [
                    { "type": "Ready", "status": "True" },
                    { "type": "LiveMigratable", "status": status },
                ],
            }))
        };
        assert!(live_migratable(&condition("True")));
        assert!(!live_migratable(&condition("False")));
        assert!(!live_migratable(&instance_with(
            json!({ "phase": "Running" })
        )));
    }

    fn migratable_on(node: &str) -> DynamicObject {
        instance_with(json!({
            "nodeName": node,
            "conditions": [{ "type": "LiveMigratable", "status": "True" }],
        }))
    }

    fn nodes(names: &[&str]) -> Vec<Candidate> {
        names.iter().map(|name| candidate(name)).collect()
    }

    #[test]
    fn a_migration_needs_another_schedulable_node() {
        let vmi = migratable_on("node-0");
        assert_eq!(
            migration_blocker(&vmi, Some(&nodes(&["node-0", "node-1"]))),
            None
        );
        assert!(migration_blocker(&vmi, Some(&nodes(&["node-0"]))).is_some());
        assert!(migration_blocker(&vmi, Some(&[])).is_some());
    }

    #[test]
    fn a_vm_on_a_node_that_was_cordoned_can_still_move_to_the_one_left() {
        let vmi = migratable_on("node-0");
        assert_eq!(migration_blocker(&vmi, Some(&nodes(&["node-1"]))), None);
    }

    #[test]
    fn a_vm_that_cant_live_migrate_is_blocked_whatever_the_nodes() {
        let vmi = instance_with(json!({ "nodeName": "node-0" }));
        assert_eq!(
            migration_blocker(&vmi, Some(&nodes(&["node-0", "node-1", "node-2"]))),
            Some("the vm is not live migratable")
        );
    }

    #[test]
    fn nodes_that_cant_be_listed_leave_it_to_kubevirt() {
        assert_eq!(migration_blocker(&migratable_on("node-0"), None), None);
    }

    #[test]
    fn lifecycle_requests_go_to_the_kubevirt_subresource_api() {
        assert_eq!(
            subresources_path("hvm-abc"),
            "/apis/subresources.kubevirt.io/v1/namespaces/hvm-abc/virtualmachines"
        );
    }

    #[test]
    fn a_failed_instance_says_where_it_was_how_it_got_there_and_why() {
        let vmi = instance_with(json!({
            "phase": "Failed",
            "nodeName": "node-1",
            "phaseTransitionTimestamps": [
                { "phase": "Failed", "phaseTransitionTimestamp": "2026-12-30T19:29:30Z" },
                { "phase": "Pending", "phaseTransitionTimestamp": "2026-12-30T19:22:40Z" },
                { "phase": "Scheduled", "phaseTransitionTimestamp": "2026-12-30T19:22:50Z" },
            ],
            "conditions": [
                { "type": "Ready", "status": "False", "reason": "PodTerminating", "message": "pod gone" },
                { "type": "LiveMigratable", "status": "True" },
                { "type": "Synchronized", "status": "False" },
            ],
        }));
        assert_eq!(
            failure_detail(&vmi),
            "node node-1; phases Pending > Scheduled > Failed; \
             Ready=False: PodTerminating, pod gone; Synchronized=False: no reason given"
        );
    }

    #[test]
    fn a_failed_instance_that_never_got_a_node_still_has_something_to_say() {
        let vmi = instance_with(json!({ "phase": "Failed" }));
        assert_eq!(failure_detail(&vmi), "node never assigned");
    }

    #[test]
    fn the_node_a_vm_runs_on_is_read_from_its_status() {
        let vmi = instance_with(json!({ "nodeName": "node-a", "phase": "Running" }));
        assert_eq!(node_name(&vmi), Some("node-a"));
        assert_eq!(node_name(&instance_with(json!({}))), None);
    }

    fn node(ready: &str, cordoned: bool) -> Node {
        use k8s_openapi::api::core::v1::{NodeCondition, NodeSpec, NodeStatus};
        Node {
            metadata: ObjectMeta {
                labels: Some(BTreeMap::from([(
                    KUBEVIRT_SCHEDULABLE_LABEL.to_owned(),
                    "true".to_owned(),
                )])),
                ..ObjectMeta::default()
            },
            spec: Some(NodeSpec {
                unschedulable: Some(cordoned),
                ..NodeSpec::default()
            }),
            status: Some(NodeStatus {
                conditions: Some(vec![NodeCondition {
                    type_: "Ready".to_owned(),
                    status: ready.to_owned(),
                    ..NodeCondition::default()
                }]),
                ..NodeStatus::default()
            }),
        }
    }

    #[test]
    fn only_ready_uncordoned_nodes_kubevirt_can_use_take_a_vm() {
        assert!(schedulable(&node("True", false)));
        assert!(!schedulable(&node("False", false)));
        assert!(!schedulable(&node("True", true)));
        assert!(!schedulable(&Node::default()));

        let with_label = |value: Option<&str>| {
            let mut node = node("True", false);
            node.metadata.labels = value.map(|value| {
                BTreeMap::from([(KUBEVIRT_SCHEDULABLE_LABEL.to_owned(), value.to_owned())])
            });
            node
        };
        assert!(schedulable(&with_label(Some("true"))));
        assert!(!schedulable(&with_label(Some("false"))));
        assert!(!schedulable(&with_label(None)));
    }

    #[test]
    fn migrations_name_the_vm_and_carry_the_run_label() {
        let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
            "kubevirt.io",
            "v1",
            "VirtualMachineInstanceMigration",
        ));
        let migration = migration_object(&resource, "stress", "hvm-abc-000", "abc", 255, None);

        assert_eq!(migration.metadata.name.as_deref(), Some("hvm-abc-000-ff"));
        assert!(migration.data["spec"]["addedNodeSelector"].is_null());
        assert_eq!(migration.metadata.namespace.as_deref(), Some("stress"));
        assert_eq!(migration.data["spec"]["vmiName"], "hvm-abc-000");
        assert_eq!(
            migration
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(RUN_LABEL))
                .map(String::as_str),
            Some("abc")
        );
        assert_eq!(
            DynamicObject::url_path(&resource, Some("stress")),
            "/apis/kubevirt.io/v1/namespaces/stress/virtualmachineinstancemigrations"
        );
    }

    #[test]
    fn a_pinned_migration_selects_the_target_by_hostname() {
        let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(
            "kubevirt.io",
            "v1",
            "VirtualMachineInstanceMigration",
        ));
        let migration = migration_object(&resource, "stress", "vm", "abc", 1, Some("node-0"));

        assert_eq!(migration.data["spec"]["vmiName"], "vm");
        assert_eq!(
            migration.data["spec"]["addedNodeSelector"]["kubernetes.io/hostname"],
            "node-0"
        );
    }

    fn named(name: &str, hostname: Option<&str>) -> Node {
        let mut node = node("True", false);
        node.metadata.name = Some(name.to_owned());
        if let Some(hostname) = hostname {
            node.metadata
                .labels
                .get_or_insert_default()
                .insert(HOSTNAME_LABEL.to_owned(), hostname.to_owned());
        }
        node
    }

    fn candidate(name: &str) -> Candidate {
        Candidate {
            name: name.to_owned(),
            hostname: name.to_owned(),
        }
    }

    #[test]
    fn candidates_are_the_schedulable_nodes_by_name_with_their_hostnames() {
        let mut cordoned = named("node-9", None);
        cordoned.spec = node("True", true).spec;
        let nodes = [
            named("node-2", None),
            named("node-0", Some("node-0.example")),
            cordoned,
            named("node-1", None),
        ];

        assert_eq!(
            candidates(&nodes),
            [
                Candidate {
                    name: "node-0".to_owned(),
                    hostname: "node-0.example".to_owned()
                },
                candidate("node-1"),
                candidate("node-2"),
            ]
        );
    }

    #[test]
    fn a_target_is_never_the_node_the_vm_is_on() {
        let nodes = [
            candidate("node-0"),
            candidate("node-1"),
            candidate("node-2"),
        ];
        assert!((0..300).all(|entropy| {
            choose_target(&nodes, "node-1", entropy).is_some_and(|target| target.name != "node-1")
        }));
    }

    #[test]
    fn every_other_node_gets_chosen_sooner_or_later() {
        let nodes = [
            candidate("node-0"),
            candidate("node-1"),
            candidate("node-2"),
        ];
        let chosen: BTreeSet<&str> = (0..300)
            .filter_map(|entropy| choose_target(&nodes, "node-2", entropy))
            .map(|target| target.name.as_str())
            .collect();
        assert_eq!(chosen, BTreeSet::from(["node-0", "node-1"]));
    }

    #[test]
    fn the_same_entropy_chooses_the_same_node() {
        let nodes = [
            candidate("node-0"),
            candidate("node-1"),
            candidate("node-2"),
        ];
        assert_eq!(
            choose_target(&nodes, "node-0", 7),
            choose_target(&nodes, "node-0", 7)
        );
    }

    #[test]
    fn with_nowhere_else_to_go_there_is_no_target() {
        assert_eq!(choose_target(&[candidate("node-0")], "node-0", 3), None);
        assert_eq!(choose_target(&[], "node-0", 3), None);
        // A vm whose node isn't a candidate, ie because it was just cordoned,
        // can go to any of them.
        assert_eq!(
            choose_target(&[candidate("node-1")], "node-0", 3).map(|target| target.name.as_str()),
            Some("node-1")
        );
    }

    fn snapshot_class(name: &str, driver: &str, default: bool) -> DynamicObject {
        let mut class: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "snapshot.storage.k8s.io/v1",
            "kind": "VolumeSnapshotClass",
            "metadata": { "name": name },
            "driver": driver,
            "deletionPolicy": "Delete",
        }))
        .expect("class json must be a valid object");
        if default {
            class.metadata.annotations = Some(BTreeMap::from([(
                DEFAULT_SNAPSHOT_CLASS_ANNOTATION.to_owned(),
                "true".to_owned(),
            )]));
        }
        class
    }

    #[test]
    fn the_snapshot_class_must_be_for_the_driver_of_the_storage_class() {
        let classes = [
            snapshot_class("longhorn-snapshot", "driver.longhorn.io", false),
            snapshot_class("syno-snap", "csi.san.synology.com", false),
        ];
        assert_eq!(
            pick_snapshot_class(&classes, "csi.san.synology.com"),
            Some(("syno-snap".to_owned(), "csi.san.synology.com".to_owned()))
        );
        assert_eq!(pick_snapshot_class(&classes, "ebs.csi.aws.com"), None);
        assert_eq!(pick_snapshot_class(&[], "csi.san.synology.com"), None);
    }

    #[test]
    fn a_default_snapshot_class_wins_otherwise_the_first_by_name() {
        let driver = "csi.san.synology.com";
        let classes = [
            snapshot_class("b", driver, false),
            snapshot_class("c", driver, true),
            snapshot_class("a", driver, false),
        ];
        assert_eq!(
            pick_snapshot_class(&classes, driver).map(|(name, _)| name),
            Some("c".to_owned())
        );
        assert_eq!(
            pick_snapshot_class(
                &classes[..1]
                    .iter()
                    .chain(&classes[2..])
                    .cloned()
                    .collect::<Vec<_>>(),
                driver
            )
            .map(|(name, _)| name),
            Some("a".to_owned())
        );
    }

    fn setting(value: &str, default: &str) -> DynamicObject {
        serde_json::from_value(json!({
            "apiVersion": "harvesterhci.io/v1beta1",
            "kind": "Setting",
            "metadata": { "name": "csi-driver-config" },
            "value": value,
            "default": default,
        }))
        .expect("setting json must be a valid object")
    }

    #[test]
    fn harvester_needs_a_snapshot_class_configured_for_the_driver() {
        let configured = r#"{"csi.san.synology.com":{"volumeSnapshotClassName":"syno-snap"}}"#;
        assert_eq!(
            check_csi_driver_config(&setting(configured, ""), "csi.san.synology.com"),
            Ok(())
        );
        // An unset value falls back to the default one.
        assert_eq!(
            check_csi_driver_config(&setting("", configured), "csi.san.synology.com"),
            Ok(())
        );
        assert!(
            check_csi_driver_config(&setting(configured, ""), "driver.longhorn.io")
                .is_err_and(|why| why.contains("driver.longhorn.io"))
        );
    }

    #[test]
    fn a_harvester_setting_that_cant_be_understood_doesnt_block_snapshots() {
        assert_eq!(check_csi_driver_config(&setting("", ""), "x"), Ok(()));
        assert_eq!(
            check_csi_driver_config(&setting("not json", ""), "x"),
            Ok(())
        );
    }

    #[test]
    fn each_kind_of_snapshot_asks_for_the_whole_vm() {
        let harvester = SnapshotApi::Harvester.spec("vm-1");
        assert_eq!(harvester["type"], "snapshot");
        assert_eq!(harvester["source"]["kind"], "VirtualMachine");
        assert_eq!(harvester["source"]["apiGroup"], "kubevirt.io");
        assert_eq!(harvester["source"]["name"], "vm-1");

        let kubevirt = SnapshotApi::Kubevirt.spec("vm-1");
        assert!(kubevirt["type"].is_null());
        assert_eq!(kubevirt["source"], harvester["source"]);
    }

    #[test]
    fn snapshots_are_served_from_the_right_paths() {
        assert_eq!(
            DynamicObject::url_path(&SnapshotApi::Harvester.resource(), Some("ns")),
            "/apis/harvesterhci.io/v1beta1/namespaces/ns/virtualmachinebackups"
        );
        assert_eq!(
            DynamicObject::url_path(&SnapshotApi::Kubevirt.resource(), Some("ns")),
            "/apis/snapshot.kubevirt.io/v1beta1/namespaces/ns/virtualmachinesnapshots"
        );
    }

    #[test]
    fn a_snapshot_is_ready_failed_or_still_going() {
        let with = |status: serde_json::Value| {
            serde_json::from_value::<DynamicObject>(json!({
                "apiVersion": "snapshot.kubevirt.io/v1beta1",
                "kind": "VirtualMachineSnapshot",
                "metadata": { "name": "snap" },
                "status": status,
            }))
            .expect("snapshot json must be a valid object")
        };
        assert_eq!(
            snapshot_state(&with(json!({ "readyToUse": true, "phase": "Succeeded" }))),
            SnapshotState::Ready
        );
        assert_eq!(
            snapshot_state(&with(json!({ "readyToUse": false, "phase": "InProgress" }))),
            SnapshotState::Pending
        );
        assert_eq!(snapshot_state(&with(json!({}))), SnapshotState::Pending);
        assert_eq!(
            snapshot_state(&with(
                json!({ "phase": "Failed", "error": { "message": "no space" } })
            )),
            SnapshotState::Failed("no space".to_owned())
        );
        assert_eq!(
            snapshot_state(&with(json!({ "phase": "Failed" }))),
            SnapshotState::Failed("no reason was reported".to_owned())
        );
    }

    #[test]
    fn everything_the_run_makes_is_labelled_with_the_run() {
        let labels = run_labels("abc");
        assert_eq!(labels.get(RUN_LABEL).map(String::as_str), Some("abc"));
        assert_eq!(
            labels
                .get("app.kubernetes.io/managed-by")
                .map(String::as_str),
            Some("hvmstress")
        );
    }

    #[test]
    fn a_migration_phase_is_read_once_it_is_reported() {
        assert_eq!(
            migration_phase(&instance_with(json!({ "phase": "Succeeded" }))),
            Some("Succeeded")
        );
        assert_eq!(migration_phase(&instance_with(json!({}))), None);
    }

    #[test]
    fn created_namespaces_are_named_and_marked_as_ours() {
        let namespace = namespace_manifest("hvm-abc");
        assert_eq!(namespace.metadata.name.as_deref(), Some("hvm-abc"));
        assert_eq!(
            namespace
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get("app.kubernetes.io/managed-by"))
                .map(String::as_str),
            Some("hvmstress")
        );
    }

    #[test]
    fn attempted_vms_are_remembered_once_in_order() {
        let attempted = Attempted::default();
        ["b", "a", "b"]
            .into_iter()
            .for_each(|name| attempted.insert(name));
        assert_eq!(attempted.names(), ["a", "b"]);
    }

    #[test]
    fn instance_state_reads_uid_and_phase() {
        assert_eq!(
            instance_state(&instance("u-1", Some("Running"))),
            Some(("u-1", "Running"))
        );
    }

    #[test]
    fn instance_state_is_none_until_a_phase_is_reported() {
        assert_eq!(instance_state(&instance("u-1", None)), None);
    }
}
