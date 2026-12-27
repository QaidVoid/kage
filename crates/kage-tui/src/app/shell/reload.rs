//! Fingerprinted staging for a checked native shell reload. One pass
//! resolves the settings documents, the selected checked theme and the
//! prepared packages, hashes them into one fingerprint, and refuses the
//! whole staging when any input fails its check. Nothing here installs,
//! revokes or runs a package; the swap itself stays with the command
//! host and its dispatcher.

use std::path::Path;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use kage_core::config::composition::{Environment, Origin};
use kage_core::highlight::Highlights;
use kage_core::options::OptionStore;
use kage_plugin::typed_input::CommandIds;
use kage_plugin::typed_input::api::Capability;
use kage_plugin::typed_input::extension::Prepared;
use kage_plugin::typed_input::settings::{Roots, Settings};

use crate::theme::{CheckedTheme, ThemeGroups, resolve_typed};

use super::{PackageKeys, Shell};

/// The checked theme a staging selected, ready for [`Shell::build`].
#[derive(Clone)]
pub struct SelectedTheme {
    /// The name the build closure is asked to load: the option pick a
    /// bundled selection resolves through, otherwise the configured
    /// name.
    pub name: String,
    /// The checked groups of that name, with their terminal palette
    /// compiled.
    pub groups: ThemeGroups,
}

/// One staged reload: the resolved settings, the prepared packages, the
/// checked theme they select, the host tip they build slots from, and
/// the fingerprint that binds all of them together.
pub struct StagedReload {
    settings: Settings,
    packages: Vec<Prepared>,
    defaults: Vec<Vec<(String, String)>>,
    theme: SelectedTheme,
    tip: usize,
    fingerprint: [u8; 32],
}

impl StagedReload {
    /// Resolve and check one reload offer before any install. The
    /// settings documents resolve through [`Roots::resolve`], the
    /// theme named by the resolved settings is captured from
    /// `theme_root` when it is not bundled, and every package must
    /// already carry the exact grants its consent gave it (a package
    /// prepared with fewer grants than it requests fails its own
    /// preparation and never reaches this call). A failure of any
    /// input refuses the whole staging with its reason and the caller
    /// keeps the running generation.
    ///
    /// `defaults` mirrors [`PackageKeys::defaults`] per package, so the
    /// rebuild can restore the host-approved shortcuts.
    ///
    /// # Errors
    ///
    /// Returns the settings, option or theme refusal. No partial
    /// staging is returned.
    #[expect(
        clippy::too_many_arguments,
        reason = "one staging resolves every checked input in one pass"
    )]
    pub fn stage(
        roots: &Roots<'_>,
        environment: &Environment,
        commands: CommandIds<'_>,
        builtin: &[&str],
        overridable: &[&str],
        theme_root: Option<&Path>,
        tip: usize,
        packages: Vec<Prepared>,
        defaults: Vec<Vec<(String, String)>>,
    ) -> Result<Self, String> {
        let settings = roots
            .resolve(environment, commands, builtin, overridable)
            .map_err(|error| format!("settings: {error}"))?;
        let config = &settings.resolved.config;
        let (store, errors) = OptionStore::from_config(config);
        if !errors.is_empty() {
            return Err("invalid shell options".into());
        }
        let options = Arc::new(Mutex::new(store));
        let theme_name = config.ui.theme.clone();
        let mut picked: Option<(String, [u8; 32])> = None;
        let groups = resolve_typed(&theme_name, Some(&options), |name| {
            let root =
                theme_root.ok_or_else(|| format!("theme `{name}`: no checked theme directory"))?;
            let (checked, revision) = CheckedTheme::read_revision(root, name)
                .map_err(|error| format!("theme `{name}`: {error}"))?;
            let groups = checked.terminal_groups()?;
            picked = Some((name.to_owned(), revision));
            Ok(groups)
        })?;
        // A bundled selection has no source document; the configured
        // name stands in for its revision, because a bundled palette
        // never changes and the settings revisions already bind the
        // document that named it. The build closure is asked for the
        // name the resolver actually loads: for a bundled selection
        // that is the option pick, not the configured name.
        let picked_name = picked.as_ref().map(|(name, _)| name.clone());
        let theme_revision =
            picked.map_or_else(|| bundled_revision(&theme_name), |(_, revision)| revision);
        let mut highlights = Highlights::new();
        highlights.set_base(
            theme_name.clone(),
            groups.transparent,
            groups.groups.clone(),
        );
        highlights
            .check_links()
            .map_err(|_| "invalid theme links".to_owned())?;
        let fingerprint = fingerprint_of(&settings, &theme_name, theme_revision, &packages);
        Ok(Self {
            settings,
            packages,
            defaults,
            theme: SelectedTheme {
                name: picked_name.unwrap_or_else(|| theme_name.clone()),
                groups,
            },
            tip,
            fingerprint,
        })
    }

    /// The fingerprint of the resolved inputs. A reload whose
    /// fingerprint equals the installed one performs no swap.
    #[must_use]
    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    /// The settings this staging resolved.
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The packages this staging carries, in the order the host
    /// prepared them.
    #[must_use]
    pub fn packages(&self) -> &[Prepared] {
        &self.packages
    }

    /// The checked theme this staging selected.
    #[must_use]
    pub fn theme(&self) -> &SelectedTheme {
        &self.theme
    }

    /// Build the shell this staging describes: the same settings,
    /// packages, theme groups and tip the swap installs. Building never
    /// runs a package.
    ///
    /// # Errors
    ///
    /// Returns the shell build refusal. A successful
    /// [`Self::stage`] already checked every input, so this fails only
    /// when the resolved inputs changed between the two steps.
    pub fn build_shell(&self) -> Result<Shell, String> {
        let borrowed: Vec<Vec<(&str, &str)>> = self
            .defaults
            .iter()
            .map(|defaults| {
                defaults
                    .iter()
                    .map(|(keys, name)| (keys.as_str(), name.as_str()))
                    .collect()
            })
            .collect();
        let keys: Vec<PackageKeys<'_>> = self
            .packages
            .iter()
            .zip(&borrowed)
            .map(|(program, defaults)| PackageKeys { program, defaults })
            .collect();
        let theme = self.theme.clone();
        Shell::build(&self.settings, &keys, self.tip, move |name| {
            if name == theme.name {
                Ok(theme.groups.clone())
            } else {
                Err(format!(
                    "theme `{name}`: not the theme this staging checked"
                ))
            }
        })
    }

    /// Consume the staging into its checked parts for the swap. Only a
    /// changed fingerprint reaches this.
    pub(crate) fn into_parts(self) -> (Settings, Vec<Prepared>) {
        (self.settings, self.packages)
    }
}

/// The revision stand-in for a bundled theme: the name under a fixed
/// domain, since a bundled palette never changes.
fn bundled_revision(name: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"kage.theme.bundled.v1");
    hash.update((name.len() as u64).to_le_bytes());
    hash.update(name.as_bytes());
    hash.finalize().into()
}

/// One stable byte per checked capability. Existing letters must stay
/// fixed: they feed the reload fingerprint, so a re-lettering would
/// read as a spurious change.
fn capability_byte(capability: Capability) -> u8 {
    match capability {
        Capability::DraftInsert => b'd',
        Capability::SessionStatus => b's',
        Capability::ObserveKeys => b'o',
        Capability::HookEvents => b'h',
        Capability::Context => b'c',
        Capability::SessionWrite => b'w',
    }
}

/// The stable display name of one settings origin, in map order.
fn origin_name(origin: Origin) -> &'static str {
    match origin {
        Origin::Default => "default",
        Origin::User => "user",
        Origin::Managed => "managed",
        Origin::Project => "project",
        Origin::Environment => "environment",
    }
}

/// Hash every resolved input and trust decision of one reload offer:
/// each settings document revision, the selected theme's checked
/// revision, and per package its owner, source revision, granted
/// capabilities and the plugin loads decision the resolved settings
/// make for it. Owner order is case-insensitive so a reorder of the
/// same packages does not read as a change.
fn fingerprint_of(
    settings: &Settings,
    theme_name: &str,
    theme_revision: [u8; 32],
    packages: &[Prepared],
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"kage.shell.reload.v1");
    hash.update((settings.revisions.len() as u64).to_le_bytes());
    for (origin, revision) in &settings.revisions {
        let name = origin_name(*origin);
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update(revision);
    }
    hash.update((theme_name.len() as u64).to_le_bytes());
    hash.update(theme_name.as_bytes());
    hash.update(theme_revision);
    let mut owners: Vec<&Prepared> = packages.iter().collect();
    owners.sort_by(|a, b| {
        a.registration()
            .owner
            .to_ascii_lowercase()
            .cmp(&b.registration().owner.to_ascii_lowercase())
    });
    for package in owners {
        let registration = package.registration();
        hash.update((registration.owner.len() as u64).to_le_bytes());
        hash.update(registration.owner.as_bytes());
        hash.update(registration.revision);
        hash.update((registration.capabilities.len() as u64).to_le_bytes());
        for capability in &registration.capabilities {
            hash.update([capability_byte(*capability)]);
        }
        let loads = settings.resolved.config.plugins.loads(&registration.owner);
        hash.update([u8::from(loads)]);
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests;
