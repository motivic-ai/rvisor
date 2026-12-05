use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use rvisor_protocol::TenantId;

use crate::routes::now_unix_ms;

use super::model::{
    MAX_VARIANT_POOLS_PER_TEMPLATE, ResolvedVariantRouting, ServerTemplateSpec, VariantPoolError,
    VariantPoolSpec,
};

struct StoredTemplate {
    spec: ServerTemplateSpec,
    /// Variant pools keyed by variant name (unique per template by `BTreeMap` invariant).
    pools: BTreeMap<String, VariantPoolSpec>,
}

#[derive(Default)]
struct RegistryInner {
    /// `(tenant_id, template_name) -> StoredTemplate`.
    templates: BTreeMap<(TenantId, String), StoredTemplate>,
    /// Secondary index `(tenant_id, effective_service_id) -> template_name`.
    service_index: BTreeMap<(TenantId, String), String>,
}

/// Thread-safe, tenant-isolated registry of `ServerTemplate` blueprints and attached
/// named `VariantPoolSpec` pools.
#[derive(Clone, Default)]
pub struct VariantPoolRegistry {
    inner: Arc<RwLock<RegistryInner>>,
}

impl fmt::Debug for VariantPoolRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.inner.read().map(|g| g.templates.len()).unwrap_or(0);
        f.debug_struct("VariantPoolRegistry")
            .field("templates", &count)
            .finish()
    }
}

impl VariantPoolRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a new `ServerTemplate` for `spec.tenant_id`, failing with
    /// [`VariantPoolError::AlreadyExists`] if one with the same name already exists.
    pub fn create_template(
        &self,
        spec: ServerTemplateSpec,
    ) -> Result<ServerTemplateSpec, VariantPoolError> {
        self.put_template_inner(spec, false).map(|(saved, _)| saved)
    }

    /// Create or update a `ServerTemplate` for `spec.tenant_id`.
    ///
    /// Returns `(saved_spec, created)` where `created` is `true` on initial creation.
    /// Existing attached variant pools are preserved across template updates.
    pub fn upsert_template(
        &self,
        spec: ServerTemplateSpec,
    ) -> Result<(ServerTemplateSpec, bool), VariantPoolError> {
        self.put_template_inner(spec, true)
    }

    fn put_template_inner(
        &self,
        mut spec: ServerTemplateSpec,
        allow_overwrite: bool,
    ) -> Result<(ServerTemplateSpec, bool), VariantPoolError> {
        spec.normalize_and_validate()?;
        let tenant_id = spec.tenant_id;
        let name = spec.name.clone();
        let new_service_id = spec.effective_service_id().to_owned();

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let key = (tenant_id, name.clone());
        let existed = guard.templates.contains_key(&key);
        if existed && !allow_overwrite {
            return Err(VariantPoolError::AlreadyExists(name));
        }

        // Enforce unique `(tenant_id, effective_service_id)` across templates so ingress lookup
        // is always unambiguous.
        if let Some(owner_template) = guard
            .service_index
            .get(&(tenant_id, new_service_id.clone()))
            && owner_template != &name
        {
            return Err(VariantPoolError::ServiceIdConflict {
                service_id: new_service_id,
                existing_template: owner_template.clone(),
            });
        }

        let now = now_unix_ms();
        if let Some(existing) = guard.templates.get_mut(&key) {
            let old_service_id = existing.spec.effective_service_id().to_owned();
            spec.created_at_unix_ms = existing.spec.created_at_unix_ms;
            spec.updated_at_unix_ms = now.max(existing.spec.updated_at_unix_ms);
            existing.spec = spec.clone();
            if old_service_id != new_service_id {
                guard.service_index.remove(&(tenant_id, old_service_id));
                guard
                    .service_index
                    .insert((tenant_id, new_service_id), name);
            }
            Ok((spec, false))
        } else {
            if spec.created_at_unix_ms == 0 {
                spec.created_at_unix_ms = now;
            }
            if spec.updated_at_unix_ms == 0 {
                spec.updated_at_unix_ms = spec.created_at_unix_ms;
            }
            guard
                .service_index
                .insert((tenant_id, new_service_id), name);
            guard.templates.insert(
                key,
                StoredTemplate {
                    spec: spec.clone(),
                    pools: BTreeMap::new(),
                },
            );
            Ok((spec, true))
        }
    }

    /// Look up one `ServerTemplate` and its attached variant pools for `tenant_id`.
    pub fn get_template(
        &self,
        tenant_id: TenantId,
        name: &str,
    ) -> Option<(ServerTemplateSpec, Vec<VariantPoolSpec>)> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .templates
            .get(&(tenant_id, name.to_owned()))
            .map(|entry| (entry.spec.clone(), entry.pools.values().cloned().collect()))
    }

    /// List all `ServerTemplate`s owned by `tenant_id`, sorted deterministically by name.
    pub fn list_templates(
        &self,
        tenant_id: TenantId,
    ) -> Vec<(ServerTemplateSpec, Vec<VariantPoolSpec>)> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .templates
            .iter()
            .filter(|((tid, _), _)| *tid == tenant_id)
            .map(|(_, entry)| (entry.spec.clone(), entry.pools.values().cloned().collect()))
            .collect()
    }

    /// Delete `(tenant_id, name)` and detach all of its variant pools.
    ///
    /// Returns `true` if a template existed and was removed.
    pub fn delete_template(&self, tenant_id: TenantId, name: &str) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(removed) = guard.templates.remove(&(tenant_id, name.to_owned())) else {
            return false;
        };
        let sid = removed.spec.effective_service_id().to_owned();
        guard.service_index.remove(&(tenant_id, sid));
        true
    }

    /// Create or update a named variant pool attached to `(spec.tenant_id, spec.template_name)`.
    ///
    /// Returns `(saved_pool, created)` where `created` is `true` on initial creation.
    pub fn upsert_variant_pool(
        &self,
        mut spec: VariantPoolSpec,
    ) -> Result<(VariantPoolSpec, bool), VariantPoolError> {
        spec.normalize_and_validate()?;
        let tenant_id = spec.tenant_id;
        let template_name = spec.template_name.clone();
        let variant = spec.variant.clone();

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.templates.get_mut(&(tenant_id, template_name.clone())) else {
            return Err(VariantPoolError::TemplateNotFound(template_name));
        };

        let now = now_unix_ms();
        if let Some(existing) = entry.pools.get_mut(&variant) {
            spec.created_at_unix_ms = existing.created_at_unix_ms;
            spec.updated_at_unix_ms = now.max(existing.updated_at_unix_ms);
            *existing = spec.clone();
            Ok((spec, false))
        } else {
            if entry.pools.len() >= MAX_VARIANT_POOLS_PER_TEMPLATE {
                return Err(VariantPoolError::LimitExceeded(format!(
                    "server template `{template_name}` already has {MAX_VARIANT_POOLS_PER_TEMPLATE} variant pools"
                )));
            }
            if spec.created_at_unix_ms == 0 {
                spec.created_at_unix_ms = now;
            }
            if spec.updated_at_unix_ms == 0 {
                spec.updated_at_unix_ms = spec.created_at_unix_ms;
            }
            entry.pools.insert(variant, spec.clone());
            Ok((spec, true))
        }
    }

    /// Look up one variant pool on `(tenant_id, template_name)`.
    pub fn get_variant_pool(
        &self,
        tenant_id: TenantId,
        template_name: &str,
        variant: &str,
    ) -> Option<VariantPoolSpec> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .templates
            .get(&(tenant_id, template_name.to_owned()))
            .and_then(|entry| entry.pools.get(variant).cloned())
    }

    /// List all variant pools attached to `(tenant_id, template_name)`, sorted by variant name.
    ///
    /// Returns `None` if the template does not exist for `tenant_id`.
    pub fn list_variant_pools(
        &self,
        tenant_id: TenantId,
        template_name: &str,
    ) -> Option<Vec<VariantPoolSpec>> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .templates
            .get(&(tenant_id, template_name.to_owned()))
            .map(|entry| entry.pools.values().cloned().collect())
    }

    /// Remove a variant pool from `(tenant_id, template_name)`.
    pub fn delete_variant_pool(
        &self,
        tenant_id: TenantId,
        template_name: &str,
        variant: &str,
    ) -> Result<(), VariantPoolError> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard
            .templates
            .get_mut(&(tenant_id, template_name.to_owned()))
        else {
            return Err(VariantPoolError::TemplateNotFound(template_name.to_owned()));
        };
        if entry.pools.remove(variant).is_none() {
            return Err(VariantPoolError::VariantNotFound {
                template_name: template_name.to_owned(),
                variant: variant.to_owned(),
            });
        }
        Ok(())
    }

    /// Resolve multi-variant routing configuration bound to `(tenant_id, service_id)` for
    /// `GET /internal/v1/ingress/lookup`.
    ///
    /// Returns `None` when no template binds `service_id` for `tenant_id`, or when the bound
    /// template has no variant pools, no rules, and no `default_variant` configured.
    pub fn lookup_routing_for_service(
        &self,
        tenant_id: TenantId,
        service_id: &str,
    ) -> Option<ResolvedVariantRouting> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let template_name = guard
            .service_index
            .get(&(tenant_id, service_id.trim().to_owned()))?;
        let entry = guard.templates.get(&(tenant_id, template_name.clone()))?;
        if entry.pools.is_empty()
            && entry.spec.variant_rules.is_empty()
            && entry.spec.default_variant.is_none()
        {
            return None;
        }
        Some(ResolvedVariantRouting {
            template_name: entry.spec.name.clone(),
            default_variant: entry.spec.default_variant.clone(),
            variant_rules: entry.spec.variant_rules.clone(),
            variants: entry.pools.values().cloned().collect(),
        })
    }
}
