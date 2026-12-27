//! The messages a subsystem reads and writes, prepared before it starts.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::contract::{load_api_contract_spec, load_component_spec, ApiContractSpec};
use crate::declared::{ContractValidationReport, DeclaredSubsystem};
use crate::library::LibraryResult;
use crate::prepared_codec::{PreparedRegistry, PreparedSchemaContext};
use crate::ClientResult;

/// Messages of the SDK itself: the ID of an Operation and the timing envelope.
const SDK_MESSAGES: [&str; 3] = [
    "msg.core.common.primitive.v1/StringValue",
    "msg.internal.control.v1/RequestHeader",
    "msg.internal.control.v1/ResponseHeader",
];

/// Compares the declared endpoints with the contracts they provide and prepares
/// every message of them, of `messages` and of `contracts`.
pub(crate) fn prepare_registry(
    declared: &mut DeclaredSubsystem, messages: &BTreeSet<String>, contracts: &[&str], roots: Option<Vec<PathBuf>>,
) -> ClientResult<(Arc<PreparedRegistry>, ContractValidationReport)> {
    let context = PreparedSchemaContext::new(roots)?;
    let report = declared.validate(&context)?;
    if !report.ok() {
        let issues: Vec<String> = report.issues.iter()
            .map(|issue| format!("{}:{}: {}", issue.api_id, issue.code, issue.message)).collect();
        return Err(format!("declaration validation failed: {}", issues.join("; ")).into());
    }
    let mut contract_messages = BTreeMap::new();
    let provided = report.api_contracts.iter().map(|api| &api.id).chain(report.components.iter().map(|component| &component.id));
    for id in provided.map(String::as_str).chain(contracts.iter().copied()) {
        collect_messages(id, &context, &mut contract_messages)?;
    }
    let mut references: BTreeSet<String> = declared.registered_message_types().into_iter().collect();
    references.extend(messages.iter().cloned());
    references.extend(contract_messages.values().flatten().cloned());
    references.extend(SDK_MESSAGES.map(String::from));
    let mut registry = PreparedRegistry::new(context);
    for reference in &references {
        registry.prepare(reference)?;
    }
    for (contract, references) in contract_messages {
        let metadata = references.into_iter()
            .map(|reference| registry.get(&reference).map(|codec| (reference.clone(), codec.metadata().clone())))
            .collect::<Result<_, _>>()?;
        registry.contract_codecs.insert(contract, metadata);
    }
    Ok((Arc::new(registry), report))
}

/// Adds the messages of the contract `id`, and of the APIs of a component.
fn collect_messages(
    id: &str, context: &PreparedSchemaContext, known: &mut BTreeMap<String, BTreeSet<String>>,
) -> LibraryResult<()> {
    if known.contains_key(id) {
        return Ok(());
    }
    let mut messages = BTreeSet::new();
    if id.starts_with("component.") {
        for api in load_component_spec(id, context)?.conformance_apis {
            collect_messages(&api, context, known)?;
            messages.extend(known[&api].iter().cloned());
        }
    } else {
        messages = messages_of(load_api_contract_spec(id, context)?);
    }
    known.insert(id.into(), messages);
    Ok(())
}

/// The messages of an API; basic types have no entry in the dictionary.
fn messages_of(api: ApiContractSpec) -> BTreeSet<String> {
    let events = api.events.into_iter().map(|event| event.type_name);
    let controls = api.controls.into_iter().flat_map(|control| [control.request, control.response]);
    let procedures = api.procedures.into_iter().flat_map(|procedure| [procedure.request, procedure.response]);
    let operations = api.operations.into_iter()
        .flat_map(|operation| [operation.request, operation.feedback, operation.result].into_iter().chain(operation.state));
    events.chain(controls).chain(procedures).chain(operations).filter(|reference| reference.contains('/')).collect()
}

#[cfg(test)]
#[path = "runtime_codec_tests.rs"]
mod tests;
