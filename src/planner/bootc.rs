use std::{collections::HashMap, path::PathBuf};

use crate::{
    action::{
        base::{create_file::CreateFile, CreateDirectory, MoveDirectory, RemoveDirectory},
        common::{
            ConfigureNix, ConfigureUpstreamInitService, ProvisionDeterminateNixd, ProvisionNix,
        },
        linux::{
            provision_selinux::BOOTC_SELINUX_POLICY_PP_CONTENT, CreateUsersAndGroupsSysUsers,
            EnableSystemdUnit, ProvisionSelinux,
        },
        Action, StatefulAction,
    },
    distribution::Distribution,
    planner::{Planner, PlannerError, ShellProfileLocations},
    settings::{CommonSettings, InitSystem, InstallSettingsError},
};

use indoc::{formatdoc, indoc};

const BOOTC_SELINUX_POLICY_PP_PATH: &str = "/usr/share/selinux/packages/nix-bootc.pp";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Parser))]
pub struct Bootc {
    /// Where `/nix` read-only image will be installed in the container.
    #[cfg_attr(feature = "cli", clap(long, default_value = "/usr/lib/nix-readonly"))]
    readonly_image: PathBuf,
    /// Where `/nix` changes will be persisted in the container.
    #[cfg_attr(feature = "cli", clap(long, default_value = "/var/lib/nix-overlay"))]
    overlay: PathBuf,
    #[cfg_attr(feature = "cli", clap(long, default_value = "/etc/systemd/system"))]
    /// The directory where systemd unit files are installed.
    systemd_unit_dir: PathBuf,
    #[cfg_attr(feature = "cli", clap(flatten))]
    pub settings: CommonSettings,
}

impl Bootc {
    fn work_dir(&self) -> PathBuf {
        let mut work_dir = self.overlay.clone();
        work_dir.push("work");
        work_dir
    }

    fn upper_dir(&self) -> PathBuf {
        let mut upper_dir = self.overlay.clone();
        upper_dir.push("upper");
        upper_dir
    }

    fn systemd_unit_path(&self, unit_name: &str) -> PathBuf {
        let mut path = self.systemd_unit_dir.clone();
        path.push(unit_name);
        path
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "bootc")]
impl Planner for Bootc {
    async fn default() -> Result<Self, PlannerError> {
        Ok(Self {
            readonly_image: PathBuf::from("/usr/lib/nix-readonly"),
            overlay: PathBuf::from("/var/lib/nix-overlay"),
            systemd_unit_dir: PathBuf::from("/etc/systemd/system"),
            settings: CommonSettings::default().await?,
        })
    }

    async fn plan(&self) -> Result<Vec<StatefulAction<Box<dyn Action>>>, PlannerError> {
        let mut plan = vec![];

        // Create /usr/lib/tmpfiles.d/nix.conf file that creates the overlay directory if it is missing.
        //
        // We assume that /usr/lib/tmpfiles.d already exists. This is a reasonable assumption for Bootc,
        // which has various other files in it.
        let tmpfiles_content = formatdoc! {
            r#"
            # Create overlay directories for Nix.
            d {upper_dir} 0755 root root -
            # Work dir must be empty before overlayfs is mounted.
            R {work_dir} - - - - -
            d {work_dir} 0755 root root -
            "#,
            upper_dir = self.upper_dir().display(),
            work_dir = self.work_dir().display(),
        };
        plan.push(
            CreateFile::plan(
                "/usr/lib/tmpfiles.d/nix.conf",
                None,
                None,
                0o0644,
                tmpfiles_content,
                false,
            )
            .await
            .map_err(PlannerError::Action)?
            .boxed(),
        );

        // Create systemd mount unit that uses overlayfs to combine readonly_image and overlay and mount it to /nix.
        let nix_mount_unit_content = formatdoc! {
            r#"
            [Unit]
            Description=Overlay mount for Nix in bootc container
            DefaultDependencies=no
            Requires=local-fs.target systemd-tmpfiles-setup.service
            After=local-fs.target systemd-tmpfiles-setup.service
            Before=nix-daemon.service
            Before=nix-daemon.socket
            PropagatesStopTo=nix-daemon.service
            ConditionPathIsDirectory=/nix

            [Mount]
            What=overlay
            Where=/nix
            Type=overlay
            Options=lowerdir={readonly_image},upperdir={upper_dir},workdir={work_dir}
            DirectoryMode=0755

            [Install]
            WantedBy=sysinit.target
            RequiredBy=nix-daemon.service
            RequiredBy=nix-daemon.socket
            "#,
            readonly_image = self.readonly_image.display(),
            upper_dir = self.upper_dir().display(),
            work_dir = self.work_dir().display(),
        };
        plan.push(
            CreateFile::plan(
                self.systemd_unit_path("nix.mount"),
                None,
                None,
                0o0644,
                nix_mount_unit_content,
                false,
            )
            .await
            .map_err(PlannerError::Action)?
            .boxed(),
        );

        // Enable the nix.mount unit.
        plan.push(
            EnableSystemdUnit::plan("nix.mount")
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Create "Ensure symlinked units resolve" unit that runs after the mount unit
        let ensure_symlinked_units_resolve_content = indoc! {
            r#"
            [Unit]
            Description=Ensure Nix related units which are symlinked resolve
            After=nix.mount restore-nix-selinux-context.service
            Requires=nix.mount restore-nix-selinux-context.service
            DefaultDependencies=no

            [Service]
            Type=oneshot
            RemainAfterExit=yes
            ExecStart=/usr/bin/systemctl daemon-reload
            ExecStart=/usr/bin/systemctl restart --no-block nix-daemon.socket

            [Install]
            WantedBy=sysinit.target
            "#
        };
        plan.push(
            CreateFile::plan(
                self.systemd_unit_path("ensure-symlinked-units-resolve.service"),
                None,
                None,
                0o0644,
                ensure_symlinked_units_resolve_content.to_string(),
                false,
            )
            .await
            .map_err(PlannerError::Action)?
            .boxed(),
        );

        // Enable the ensure-symlinked-units-resolve.service.
        plan.push(
            EnableSystemdUnit::plan("ensure-symlinked-units-resolve.service")
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Create /nix directory. We'll install Nix there, then move it to the readonly image directory.
        plan.push(
            CreateDirectory::plan("/nix", None, None, 0o0755, true)
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Provision Determinate Nix if needed.
        if self.settings.distribution() == Distribution::DeterminateNix {
            plan.push(
                ProvisionDeterminateNixd::plan()
                    .await
                    .map_err(PlannerError::Action)?
                    .boxed(),
            );
        }
        // Provision Nix to the /nix directory. We'll move it to the readonly image directory later.
        let nix_settings = self.settings.clone();
        plan.push(
            ProvisionNix::plan(&nix_settings)
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Create users and groups.
        // We are following best practices for Bootc and modern systemd-based systems here
        // by creating the build group and users through systemd-sysusers.
        plan.push(
            CreateUsersAndGroupsSysUsers::plan(&self.settings, false)
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Configure Nix.
        plan.push(
            ConfigureNix::plan(ShellProfileLocations::default(), &self.settings)
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Provision SELinux.
        //
        // Bootc containers always ship with SELinux.
        // Even if /etc/selinux/config has SELINUX=disabled, it makes sense to install
        // Nix SELinux policy to avoid problems if SELinux gets enabled in a later layer.
        plan.push(
            ProvisionSelinux::plan(
                BOOTC_SELINUX_POLICY_PP_PATH.into(),
                BOOTC_SELINUX_POLICY_PP_CONTENT,
            )
            .await
            .map_err(PlannerError::Action)?
            .boxed(),
        );

        // Create a service that restores SELinux contexts for /nix after the
        // overlay mount.
        let restore_nix_selinux_context = formatdoc! {
            r#"
            [Unit]
            Description=Restore Nix SELinux context after mounting /nix
            After=nix.mount
            Requires=nix.mount
            Before=nix-daemon.socket nix-daemon.service
            DefaultDependencies=no
            ConditionSecurity=selinux

            [Service]
            Type=oneshot
            # Running the following two command takes precious time at boot,
            # unfortunately it is hard to avoid this without adding SELinux
            # denial related failure modes:
            # - SELinux configuration may not get updated across Bootc image
            #   changes (it is stored in /etc in binary format),
            # - Overlay mounted /nix might need the attributes reset.
            ExecStart=/usr/sbin/semodule --install {BOOTC_SELINUX_POLICY_PP_PATH}
            ExecStart=/usr/sbin/restorecon -R /nix

            [Install]
            WantedBy=nix-daemon.socket nix-daemon.service
            "#
        };
        plan.push(
            CreateFile::plan(
                self.systemd_unit_path("restore-nix-selinux-context.service"),
                None,
                None,
                0o0644,
                restore_nix_selinux_context.to_string(),
                false,
            )
            .await
            .map_err(PlannerError::Action)?
            .boxed(),
        );

        // Enable the restore-nix-selinux-context.service.
        plan.push(
            EnableSystemdUnit::plan("restore-nix-selinux-context.service")
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Configure upstream init service, but don't start daemon.
        plan.push(
            ConfigureUpstreamInitService::plan(InitSystem::Systemd, false)
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Remove scratch directory before moving /nix, since it lives inside /nix.
        plan.push(
            RemoveDirectory::plan(crate::settings::SCRATCH_DIR)
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Move /nix directory to readonly image directory.
        plan.push(
            MoveDirectory::plan("/nix", &self.readonly_image)
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        // Re-create an empty /nix directory. This must be created within the
        // container, because root is read-only and this is our mountpoint.
        plan.push(
            CreateDirectory::plan("/nix", None, None, 0o0755, true)
                .await
                .map_err(PlannerError::Action)?
                .boxed(),
        );

        Ok(plan)
    }

    fn settings(&self) -> Result<HashMap<String, serde_json::Value>, InstallSettingsError> {
        let Self {
            readonly_image,
            overlay,
            systemd_unit_dir,
            settings,
        } = self;
        let mut map = HashMap::default();

        map.extend(settings.settings()?);
        map.insert(
            "readonly_image".to_string(),
            serde_json::to_value(readonly_image)?,
        );
        map.insert("overlay".to_string(), serde_json::to_value(overlay)?);
        map.insert(
            "systemd_unit_dir".to_string(),
            serde_json::to_value(systemd_unit_dir)?,
        );

        // The receipt and nix-installer binary are written to this directory
        // instead of /nix, since /nix will be mounted from the readonly image.
        map.insert(
            "post_install_artifacts_dir".to_string(),
            serde_json::to_value(readonly_image)?,
        );

        Ok(map)
    }

    async fn configured_settings(
        &self,
    ) -> Result<HashMap<String, serde_json::Value>, PlannerError> {
        let default = Self::default().await?.settings()?;
        let configured = self.settings()?;

        let mut settings: HashMap<String, serde_json::Value> = HashMap::new();
        for (key, value) in configured.iter() {
            if default.get(key) != Some(value) {
                settings.insert(key.clone(), value.clone());
            }
        }

        Ok(settings)
    }

    async fn platform_check(&self) -> Result<(), PlannerError> {
        use target_lexicon::OperatingSystem;
        match target_lexicon::OperatingSystem::host() {
            OperatingSystem::Linux => Ok(()),
            host_os => Err(PlannerError::IncompatibleOperatingSystem {
                planner: self.typetag_name(),
                host_os,
            }),
        }
    }

    async fn pre_uninstall_check(&self) -> Result<(), PlannerError> {
        Ok(())
    }

    async fn pre_install_check(&self) -> Result<(), PlannerError> {
        Ok(())
    }

    fn should_self_test(&self) -> bool {
        false
    }
}
