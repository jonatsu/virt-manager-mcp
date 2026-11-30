//! Finding templates: the one place that answers which templates exist and whether one is usable.
//!
//! Every template question goes through here: the tool gates, the startup log of template problems, the lookup when a
//! VM is created or reset, and the expiry sweep's gate. Today the only templates are the config's `manage.templates`.
//! This module is the only code outside `config.rs` that reads them, so a second source joins here.

use anyhow::{Context, Result, anyhow, bail};
use virt::connect::Connect;
use virt::storage_vol::StorageVol;
use virt::sys;

use crate::config::{Manage, Template};
use crate::manage::{disk_pool, parse_disks, uses_volume, volume_format};
use crate::seed;

/// Where a template is defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// An entry of `manage.templates`.
    Config,
}

/// A template that passed its checks.
pub struct Resolved {
    #[expect(dead_code, reason = "first reader: unit 13")]
    pub origin: Origin,
    /// What the template records: its operating system, firmware, Secure Boot mode and description.
    pub spec: Template,
    /// Host path of the template's disk.
    pub path: String,
    /// Virtual size of the disk in bytes.
    pub capacity: u64,
    /// The cloud-config for a new VM's seed.
    pub user_data: String,
}

/// Whether any template source exists: a config template, or agents may make their own.
pub fn has_source(m: &Manage) -> bool {
    m.agent_templates || !m.templates.is_empty()
}

/// The names of the templates the config defines, in order.
pub fn names(m: &Manage) -> impl Iterator<Item = &str> {
    m.templates.keys().map(String::as_str)
}

/// Finds template `name` and checks it as the design requires on every use: its volume is a qcow2 in the disk pool
/// that no domain uses as a disk, and its user data, if any, is readable cloud-config that fits the seed.
pub fn resolve(conn: &Connect, m: &Manage, name: &str) -> Result<Resolved> {
    let t = m
        .templates
        .get(name)
        .ok_or_else(|| anyhow!("no template named '{name}'; list_templates shows them"))?;
    let pool = disk_pool(conn, m)?;
    let vol = StorageVol::lookup_by_name(&pool, &t.volume).map_err(|e| {
        anyhow!(
            "template volume '{}' is not in pool '{}': {}",
            t.volume,
            m.disk_pool,
            e.message()
        )
    })?;
    let format = volume_format(&vol.get_xml_desc(0)?)?;
    if format != "qcow2" {
        bail!("template volume '{}' is {format}, not qcow2", t.volume);
    }
    let path = vol.get_path()?;
    for dom in conn.list_all_domains(0)? {
        // The live XML too, for a disk hot-plugged into a running VM only. A domain that went away after the
        // listing has no disks left; its error would name it to the agent, so it is logged and skipped.
        let mut disks = Vec::new();
        let mut views = vec![sys::VIR_DOMAIN_XML_INACTIVE];
        if dom.is_active().unwrap_or(false) {
            views.push(0);
        }
        for flags in views {
            match dom.get_xml_desc(flags) {
                Ok(xml) => disks.extend(parse_disks(&xml)?),
                Err(e) => tracing::warn!("template check skipped a VM: {}", e.message()),
            }
        }
        if uses_volume(&disks, &path, &m.disk_pool, &t.volume) {
            // The VM may be one the agent cannot see, so its name goes to the log only.
            tracing::warn!(
                "template '{name}': volume '{}' is a disk of VM '{}'",
                t.volume,
                dom.get_name().unwrap_or_default()
            );
            bail!(
                "template volume '{}' is attached to a VM as a disk, and a template must never be; the server log \
                 names the VM",
                t.volume
            );
        }
    }
    let user_data = match &t.user_data {
        Some(file) => std::fs::read_to_string(file).map_err(|e| {
            tracing::warn!("template '{name}': cannot read user data {}: {e}", file.display());
            anyhow!("the user data file of template '{name}' cannot be read; the server log has the reason")
        })?,
        None => format!("{}\n", seed::CLOUD_CONFIG_HEADER),
    };
    seed::check_user_data(&user_data).with_context(|| format!("user data of template '{name}'"))?;
    Ok(Resolved {
        origin: Origin::Config,
        spec: t.clone(),
        path,
        capacity: vol.get_info()?.capacity,
        user_data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_template() -> Manage {
        let mut m = Manage::default();
        m.templates.insert(
            "debian13".into(),
            toml::from_str::<Template>("volume = 'tpl.qcow2'").unwrap(),
        );
        m
    }

    #[test]
    fn a_source_is_a_config_template_or_the_agent_switch() {
        let mut m = Manage::default();
        assert!(!has_source(&m));
        m.agent_templates = true;
        assert!(has_source(&m));
        assert!(has_source(&with_template()));
    }

    #[test]
    fn names_lists_the_config_templates_in_order() {
        let mut m = with_template();
        m.templates.insert(
            "alpine".into(),
            toml::from_str::<Template>("volume = 'a.qcow2'").unwrap(),
        );
        assert_eq!(names(&m).collect::<Vec<_>>(), ["alpine", "debian13"]);
        assert_eq!(names(&Manage::default()).count(), 0);
    }
}
