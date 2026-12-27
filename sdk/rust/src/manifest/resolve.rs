//! Which provided interface serves a requirement of a deployment.
use super::model::{
    reject_unresolved, BindingReference, BoundInterface, DeploymentManifest, InterfaceDeclaration, ManifestError, SubsystemManifest,
};
use super::python::repr_text;
use super::Result;

fn refuse<T>(message: String) -> Result<T> {
    Err(ManifestError::new(message))
}

impl DeploymentManifest {
    /// The provided interface that `requirement` of `consumer` is bound to.
    /// `target_override` replaces the binding of the deployment.
    pub fn resolve(&self, consumer: &str, requirement: &str, target_override: Option<&BindingReference>) -> Result<BoundInterface> {
        let Some(consumer_manifest) = self.subsystems.get(consumer) else {
            return refuse(format!("Deployment does not declare subsystem: {consumer}"));
        };
        let Some(required) = consumer_manifest.requires.get(requirement) else {
            return refuse(format!("Subsystem {consumer} does not declare required interface: {requirement}"));
        };
        let source = BindingReference::new(consumer, requirement);
        let shown = source.format();
        let Some(target) = target_override.or_else(|| self.bindings.get(&source)) else {
            return refuse(match required.required {
                true => format!("Required binding is missing: {shown}"),
                false => format!("Optional binding is not configured: {shown}"),
            });
        };
        let resolved = self.resolve_target(&source, required, target, &[])?;
        let provider = self.subsystem(&resolved.target_subsystem)?;
        for action in required.actions.iter().flat_map(|actions| &actions.required) {
            if let Some(unaware) = [consumer_manifest, provider].into_iter().find(|side| side.unresolved_actions.contains(action)) {
                return refuse(format!("{shown}: this process does not know required Action {action} of {}", unaware.name));
            }
            let problem = if !provider.platform_catalog.contains_key(action) {
                format!("lacks required Action {action}")
            } else if consumer_manifest.action_hashes.get(action) != provider.action_hashes.get(action) {
                format!("has an incompatible definition of {action}")
            } else if consumer_manifest.action_layout_hashes.get(action) != provider.action_layout_hashes.get(action) {
                format!("has an incompatible payload for {action}")
            } else {
                continue;
            };
            return refuse(format!("{shown}: {} {problem}", provider.name));
        }
        Ok(resolved)
    }

    pub(super) fn subsystem(&self, name: &str) -> Result<&SubsystemManifest> {
        self.subsystems.get(name).ok_or_else(|| ManifestError::new(format!("Deployment does not declare subsystem: {name}")))
    }

    /// Follows the exports of compounds to the interface that is provided.
    /// `export_path` holds the exports on the way.
    fn resolve_target(
        &self,
        source: &BindingReference,
        required: &InterfaceDeclaration,
        target: &BindingReference,
        export_path: &[String],
    ) -> Result<BoundInterface> {
        let target_ref = target.format();
        reject_unresolved(required, &format!("requires.{}", source.interface))?;
        if export_path.contains(&target_ref) {
            return refuse(format!("Export binding cycle: {} -> {target_ref}", export_path.join(" -> ")));
        }
        let Some(provider) = self.subsystems.get(&target.subsystem) else {
            return refuse(format!("Binding target subsystem is not declared: {}", target.subsystem));
        };
        let consumer_role = self.subsystems.get(&source.subsystem).map_or("", |consumer| consumer.role.as_str());
        let provider_role = repr_text(&provider.role);
        if matches!(consumer_role, "app" | "compound") && provider.role == "gateway" {
            return refuse(format!(
                "Subsystem {} with role {} cannot bind directly to gateway subsystem {}; bind through a component",
                source.subsystem, repr_text(consumer_role), target.subsystem));
        }
        if consumer_role == "compound" && provider.role != "component" {
            return refuse(format!(
                "Compound subsystem {} may bind only to component-provided interfaces; {target_ref} is provided by role {provider_role}",
                source.subsystem));
        }
        let provided = provider.provides.get(&target.interface);
        let exported = provider.exports.get(&target.interface);
        let Some(contract) = provided.map(|provided| &provided.contract).or(exported.map(|exported| &exported.contract)) else {
            return refuse(format!("Binding target does not provide or export interface: {target_ref}"));
        };
        if let Some(provided) = provided {
            reject_unresolved(provided, &format!("provides.{}", target.interface))?;
        }
        if consumer_role == "app" && exported.is_none() && provider.role != "component" {
            return refuse(format!(
                "Application subsystem {} may bind directly only to component-provided interfaces or compound exports; \
                 {target_ref} is provided by role {provider_role}", source.subsystem));
        }
        if required.cardinality != "one" {
            return refuse(format!("Unsupported binding cardinality for {}: {}", source.format(), required.cardinality));
        }
        if required.contract != *contract {
            return refuse(format!(
                "Binding contract mismatch: {} requires {}, but {target_ref} provides {contract}", source.format(), required.contract));
        }
        let mut bound = BoundInterface {
            requirement: source.interface.clone(),
            target_subsystem: target.subsystem.clone(),
            provider_interface: target.interface.clone(),
            contract: required.contract.clone(),
        };
        let Some(exported) = exported else { return Ok(bound) };

        let export_source = BindingReference::new(&provider.name, &exported.requirement);
        let shown = export_source.format();
        let Some(export_requirement) = provider.requires.get(&exported.requirement) else {
            return refuse(format!("Export requirement is not declared: {shown}"));
        };
        let Some(inner_target) = self.bindings.get(&export_source) else {
            return refuse(format!("Export source binding is missing: {shown}"));
        };
        let export_path = [export_path, &[target_ref]].concat();
        let resolved = self.resolve_target(&export_source, export_requirement, inner_target, &export_path)?;
        let physical = self.subsystem(&resolved.target_subsystem)?;
        let physical_ref = format!("{}.{}", resolved.target_subsystem, resolved.provider_interface);
        let Some(interface) = physical.provides.get(&resolved.provider_interface) else {
            return refuse(format!("Export target must resolve to a provided interface: {physical_ref}"));
        };
        if physical.role != "component" {
            return refuse(format!(
                "Export target {physical_ref} must be provided by a component subsystem, got role {}", repr_text(&physical.role)));
        }
        if interface.visibility != "public" {
            return refuse(format!("Export target must be public: {physical_ref}"));
        }
        bound.target_subsystem = resolved.target_subsystem;
        bound.provider_interface = resolved.provider_interface;
        Ok(bound)
    }
}
