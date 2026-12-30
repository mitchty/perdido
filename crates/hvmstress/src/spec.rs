use clap::Args;
use serde_json::{Value, json};

/// Label every VM carries so a run's leftovers can be found and swept.
pub const RUN_LABEL: &str = "hvmstress/run";

/// Container in the virt-launcher pod that tails the guest serial console, it
/// only exists when the VM sets `logSerialConsole: true`.
pub const CONSOLE_CONTAINER: &str = "guest-console-log";

/// Cloud-init for the guest, the serial getty is forced on so the login
/// prompt always shows up on the console that gets logged.
const USER_DATA: &str = "#cloud-config
password: changeme
chpasswd: { expire: false }
ssh_pwauth: false
runcmd:
  - systemctl enable --now serial-getty@ttyS0.service
";

/// What `--storage-class` and `--image` are until they are set. Nothing real
/// is called this, so a run that still has them can't mean anything, see
/// [`VmSpec::unset`].
const PLACEHOLDER_STORAGE_CLASS: &str = "changeme";
const PLACEHOLDER_IMAGE: &str = "default/changeme";

/// The knobs of the VM that gets stress tested. The storage class and image
/// have placeholder defaults that a real run refuses to start with.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(next_help_heading = "VM spec")]
pub struct VmSpec {
    /// StorageClass for the root disk, has to be set.
    #[arg(long, default_value = PLACEHOLDER_STORAGE_CLASS)]
    pub storage_class: String,

    /// vCPU cores per VM.
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..))]
    pub cores: u16,

    /// Memory per VM, a kubernetes quantity.
    #[arg(long, default_value = "2Gi")]
    pub memory: String,

    /// Multus network for the nic, `namespace/name`. Without one the VM is
    /// made with no network or nic at all.
    #[arg(long)]
    pub network: Option<String>,

    /// Harvester image the root disk is cloned from, `namespace/name`, has to
    /// be set.
    #[arg(long, default_value = PLACEHOLDER_IMAGE)]
    pub image: String,

    /// Root disk size, a kubernetes quantity.
    #[arg(long, default_value = "40Gi")]
    pub disk_size: String,
}

impl VmSpec {
    /// The options that are still the placeholder they default to. Nothing
    /// real has these values, so VMs made with them would just sit waiting for
    /// a disk that can't be made until the phase timeout, a quarter of an hour
    /// per VM, instead of saying what is wrong.
    pub fn unset(&self) -> Vec<&'static str> {
        [
            (
                "--storage-class",
                self.storage_class == PLACEHOLDER_STORAGE_CLASS,
            ),
            ("--image", self.image == PLACEHOLDER_IMAGE),
        ]
        .into_iter()
        .filter_map(|(flag, placeholder)| placeholder.then_some(flag))
        .collect()
    }

    /// Name of the PVC Harvester creates for the root disk of VM `name`.
    pub fn root_claim(name: &str) -> String {
        format!("{name}-root")
    }

    /// The `VirtualMachine` object for `name` in `namespace`, tagged with `run`.
    pub fn manifest(&self, name: &str, namespace: &str, run: &str) -> Value {
        let claim = Self::root_claim(name);
        // Harvester wants the claim templates as a json string in an annotation.
        let claim_templates = json!([{
            "metadata": {
                "name": claim,
                "annotations": { "harvesterhci.io/imageId": self.image },
            },
            "spec": {
                "accessModes": ["ReadWriteMany"],
                "volumeMode": "Block",
                "storageClassName": self.storage_class,
                "resources": { "requests": { "storage": self.disk_size } },
            },
        }])
        .to_string();

        let mut vm = json!({
            "apiVersion": "kubevirt.io/v1",
            "kind": "VirtualMachine",
            "metadata": {
                "name": name,
                "namespace": namespace,
                "labels": {
                    "app.kubernetes.io/managed-by": "hvmstress",
                    RUN_LABEL: run,
                },
                "annotations": {
                    "harvesterhci.io/volumeClaimTemplates": claim_templates,
                },
            },
            "spec": {
                // Manual, so KubeVirt never quietly brings a failed instance
                // back, a failure is what this tool is looking for. It does
                // mean the VM has to be started once it is made.
                "runStrategy": "Manual",
                "template": {
                    "metadata": { "labels": { "harvesterhci.io/vmName": name } },
                    "spec": {
                        "domain": {
                            "cpu": { "cores": self.cores },
                            "resources": {
                                "limits": {
                                    "cpu": self.cores.to_string(),
                                    "memory": self.memory,
                                },
                            },
                            "devices": {
                                "logSerialConsole": true,
                                "disks": [
                                    { "name": "root", "bootOrder": 1, "disk": { "bus": "virtio" } },
                                    { "name": "cloudinit", "disk": { "bus": "virtio" } },
                                ],
                            },
                        },
                        "volumes": [
                            { "name": "root", "persistentVolumeClaim": { "claimName": claim } },
                            {
                                "name": "cloudinit",
                                "cloudInitNoCloud": { "userData": USER_DATA },
                            },
                        ],
                    },
                },
            },
        });

        // The nic and the network it attaches to only make sense together, so
        // they are both there or both left out.
        if let Some(network) = &self.network {
            let template = &mut vm["spec"]["template"]["spec"];
            template["domain"]["devices"]["interfaces"] =
                json!([{ "name": "nic0", "model": "virtio", "bridge": {} }]);
            template["networks"] =
                json!([{ "name": "nic0", "multus": { "networkName": network } }]);
        }
        vm
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Harness {
        #[command(flatten)]
        spec: VmSpec,
    }

    fn spec() -> VmSpec {
        Harness::parse_from(["harness"]).spec
    }

    fn claim_templates(manifest: &Value) -> Value {
        let raw = manifest["metadata"]["annotations"]["harvesterhci.io/volumeClaimTemplates"]
            .as_str()
            .expect("annotation must be a string");
        serde_json::from_str(raw).expect("annotation must hold valid json")
    }

    #[test]
    fn defaults_are_placeholders_to_override_and_no_network() {
        assert_eq!(
            spec(),
            VmSpec {
                storage_class: "changeme".into(),
                cores: 2,
                memory: "2Gi".into(),
                network: None,
                image: "default/changeme".into(),
                disk_size: "40Gi".into(),
            }
        );
    }

    #[test]
    fn nothing_brings_a_failed_instance_back_on_its_own() {
        let vm = spec().manifest("vm-1", "default", "abc");
        assert_eq!(vm["spec"]["runStrategy"], "Manual");
        // The old boolean form would override the strategy.
        assert!(vm["spec"].get("running").is_none());
    }

    #[test]
    fn the_placeholder_defaults_are_reported_as_unset() {
        assert_eq!(spec().unset(), ["--storage-class", "--image"]);
    }

    #[test]
    fn only_what_is_still_a_placeholder_is_unset() {
        let only_class = Harness::parse_from(["harness", "--storage-class=fast"]).spec;
        assert_eq!(only_class.unset(), ["--image"]);

        let only_image = Harness::parse_from(["harness", "--image=default/ubuntu"]).spec;
        assert_eq!(only_image.unset(), ["--storage-class"]);

        let both =
            Harness::parse_from(["harness", "--storage-class=fast", "--image=default/ubuntu"]).spec;
        assert!(both.unset().is_empty());
    }

    #[test]
    fn setting_the_placeholder_by_hand_is_no_better_than_the_default() {
        let spec = Harness::parse_from([
            "harness",
            "--storage-class=changeme",
            "--image=default/changeme",
        ])
        .spec;
        assert_eq!(spec.unset(), ["--storage-class", "--image"]);
    }

    #[test]
    fn without_a_network_the_vm_has_no_nic_and_no_network() {
        let vm = spec().manifest("vm-1", "default", "abc");
        let template = &vm["spec"]["template"]["spec"];

        assert!(template.get("networks").is_none());
        assert!(template["domain"]["devices"].get("interfaces").is_none());
        // Everything else about the vm is still there.
        assert_eq!(template["domain"]["devices"]["logSerialConsole"], true);
        assert_eq!(template["volumes"][0]["name"], "root");
    }

    #[test]
    fn a_network_adds_a_nic_attached_to_it() {
        let harness = Harness::parse_from(["harness", "--network=ns/net"]);
        let vm = harness.spec.manifest("vm-1", "default", "abc");
        let template = &vm["spec"]["template"]["spec"];

        assert_eq!(
            template["domain"]["devices"]["interfaces"][0]["name"],
            template["networks"][0]["name"]
        );
        assert_eq!(template["networks"][0]["multus"]["networkName"], "ns/net");
    }

    #[test]
    fn inputs_land_in_the_right_fields() {
        let harness = Harness::parse_from([
            "harness",
            "--storage-class=fast",
            "--cores=4",
            "--memory=8Gi",
            "--network=ns/net",
            "--image=ns/img",
            "--disk-size=10Gi",
        ]);
        let vm = harness.spec.manifest("vm-1", "ns", "abc");
        let domain = &vm["spec"]["template"]["spec"];
        let claim = &claim_templates(&vm)[0];

        assert_eq!(domain["domain"]["cpu"]["cores"], 4);
        assert_eq!(domain["domain"]["resources"]["limits"]["cpu"], "4");
        assert_eq!(domain["domain"]["resources"]["limits"]["memory"], "8Gi");
        assert_eq!(domain["networks"][0]["multus"]["networkName"], "ns/net");
        assert_eq!(claim["spec"]["storageClassName"], "fast");
        assert_eq!(claim["spec"]["resources"]["requests"]["storage"], "10Gi");
        assert_eq!(
            claim["metadata"]["annotations"]["harvesterhci.io/imageId"],
            "ns/img"
        );
    }

    #[test]
    fn claim_template_name_matches_the_volume_claim() {
        let vm = spec().manifest("vm-1", "default", "abc");
        let volume = &vm["spec"]["template"]["spec"]["volumes"][0];

        assert_eq!(
            claim_templates(&vm)[0]["metadata"]["name"],
            volume["persistentVolumeClaim"]["claimName"]
        );
        assert_eq!(volume["persistentVolumeClaim"]["claimName"], "vm-1-root");
    }

    #[test]
    fn console_is_logged_and_run_is_labelled() {
        let vm = spec().manifest("vm-1", "default", "abc");

        assert_eq!(
            vm["spec"]["template"]["spec"]["domain"]["devices"]["logSerialConsole"],
            true
        );
        assert_eq!(vm["metadata"]["labels"][RUN_LABEL], "abc");
        assert_eq!(vm["metadata"]["namespace"], "default");
    }

    #[test]
    fn cloud_init_forces_the_serial_getty() {
        let vm = spec().manifest("vm-1", "default", "abc");
        let user_data =
            vm["spec"]["template"]["spec"]["volumes"][1]["cloudInitNoCloud"]["userData"]
                .as_str()
                .expect("userData must be a string");

        assert!(user_data.starts_with("#cloud-config"));
        assert!(user_data.contains("serial-getty@ttyS0"));
    }

    #[test]
    fn zero_cores_is_rejected() {
        assert!(Harness::try_parse_from(["harness", "--cores=0"]).is_err());
    }
}
