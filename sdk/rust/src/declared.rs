use std::collections::BTreeMap;

use crate::contract::{
    expand_declared_api_ids, load_api_contract_spec, load_component_spec, ApiContractSpec,
    ComponentSpec,
};
use crate::library::LibraryResult;
use crate::prepared_codec::PreparedSchemaContext;
use crate::timing::TimingSupport;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ControlContract {
    pub request_type: String,
    pub response_type: String,
    pub timing_support: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProcedureContract {
    pub request_type: String,
    pub response_type: String,
    pub timing_support: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperationContract {
    pub request_type: String,
    pub feedback_type: String,
    pub result_type: String,
    pub state_type: String,
    pub timing_support: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    pub level: String,
    pub code: String,
    pub message: String,
    pub api_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractValidationReport {
    pub api_contracts: Vec<ApiContractSpec>,
    pub components: Vec<ComponentSpec>,
    pub issues: Vec<ValidationIssue>,
}

impl ContractValidationReport {
    pub fn ok(&self) -> bool {
        !self.issues.iter().any(|issue| issue.level == "error")
    }
}

const BASIC_TYPES: [&str; 11] = [
    "bool", "bytes", "float32", "float64", "int32", "int64", "str", "string", "uint8", "uint16", "uint32",
];

fn is_known_type_name(name: &str) -> bool {
    let name = name.trim();
    let element = name.strip_suffix("_array")
        .or_else(|| name.strip_prefix("vector<")?.strip_suffix('>'))
        .or_else(|| Some(name.strip_prefix("array<")?.strip_suffix('>')?.rsplit_once(',')?.0));
    match element {
        Some(element) => is_known_type_name(element),
        None => name.contains('/') || BASIC_TYPES.contains(&name),
    }
}

#[derive(Debug, Clone, Default)]
pub struct DeclaredSubsystem {
    declared_apis: Vec<String>,
    declared_components: Vec<String>,
    published_events: BTreeMap<String, String>,
    subscribed_events: BTreeMap<String, String>,
    control_contracts: BTreeMap<String, ControlContract>,
    procedure_contracts: BTreeMap<String, ProcedureContract>,
    operation_contracts: BTreeMap<String, OperationContract>,
}

impl DeclaredSubsystem {
    /// Topics with their types, ordered by topic.
    pub fn published_events(&self) -> Vec<(&String, &String)> {
        self.published_events.iter().collect()
    }

    pub fn subscribed_events(&self) -> Vec<(&String, &String)> {
        self.subscribed_events.iter().collect()
    }

    pub fn control_contracts(&self) -> &BTreeMap<String, ControlContract> {
        &self.control_contracts
    }

    pub fn procedure_contracts(&self) -> &BTreeMap<String, ProcedureContract> {
        &self.procedure_contracts
    }

    pub fn operation_contracts(&self) -> &BTreeMap<String, OperationContract> {
        &self.operation_contracts
    }

    /// The `api.*` and `component.*` contracts that the manifest provides.
    pub fn with_contracts(mut self, apis: Vec<String>, components: Vec<String>) -> Self {
        self.declared_apis = apis;
        self.declared_components = components;
        self
    }

    #[cfg(test)]
    pub(crate) fn declare_api_contract(&mut self, api_id: impl Into<String>) -> &mut Self {
        let api_id = api_id.into();
        if !self.declared_apis.contains(&api_id) {
            self.declared_apis.push(api_id);
        }
        self
    }

    #[cfg(test)]
    pub(crate) fn declare_component(&mut self, component_id: impl Into<String>) -> &mut Self {
        let component_id = component_id.into();
        if !self.declared_components.contains(&component_id) {
            self.declared_components.push(component_id);
        }
        self
    }

    pub fn register_event_publish(
        &mut self,
        topic: impl Into<String>,
        type_name: impl Into<String>,
    ) -> &mut Self {
        self.published_events.insert(topic.into(), type_name.into());
        self
    }

    pub fn register_event_subscribe(
        &mut self,
        topic: impl Into<String>,
        type_name: impl Into<String>,
    ) -> &mut Self {
        self.subscribed_events
            .insert(topic.into(), type_name.into());
        self
    }

    pub fn register_control(
        &mut self,
        topic: impl Into<String>,
        request_type: impl Into<String>,
        response_type: impl Into<String>,
        timing: Option<TimingSupport>,
    ) -> &mut Self {
        self.control_contracts.insert(
            topic.into(),
            ControlContract {
                request_type: request_type.into(),
                response_type: response_type.into(),
                timing_support: declared_timing(timing),
            },
        );
        self
    }

    pub fn register_procedure(
        &mut self,
        name: impl Into<String>,
        request_type: impl Into<String>,
        response_type: impl Into<String>,
        timing: Option<TimingSupport>,
    ) -> &mut Self {
        self.procedure_contracts.insert(
            name.into(),
            ProcedureContract {
                request_type: request_type.into(),
                response_type: response_type.into(),
                timing_support: declared_timing(timing),
            },
        );
        self
    }

    pub fn register_operation(
        &mut self,
        name: impl Into<String>,
        request_type: impl Into<String>,
        feedback_type: impl Into<String>,
        result_type: impl Into<String>,
        state_type: impl Into<String>,
        timing: Option<TimingSupport>,
    ) -> &mut Self {
        self.operation_contracts.insert(
            name.into(),
            OperationContract {
                request_type: request_type.into(),
                feedback_type: feedback_type.into(),
                result_type: result_type.into(),
                state_type: state_type.into(),
                timing_support: declared_timing(timing),
            },
        );
        self
    }

    /// Loads the declared contracts and compares them. An endpoint whose code
    /// says nothing about timing takes the rule of its contract.
    pub fn validate(
        &mut self,
        context: &PreparedSchemaContext,
    ) -> LibraryResult<ContractValidationReport> {
        let components = self
            .declared_components
            .iter()
            .map(|id| load_component_spec(id, context))
            .collect::<LibraryResult<Vec<_>>>()?;
        let apis = expand_declared_api_ids(
            &self.declared_apis,
            &self.declared_components,
            context,
        )?;
        let contracts = apis
            .iter()
            .map(|id| load_api_contract_spec(id, context))
            .collect::<LibraryResult<Vec<_>>>()?;
        self.validate_loaded(components, contracts)
    }
    fn validate_loaded(
        &mut self,
        components: Vec<ComponentSpec>,
        api_contracts: Vec<ApiContractSpec>,
    ) -> LibraryResult<ContractValidationReport> {
        for api in &api_contracts {
            for control in &api.controls {
                if let Some(declared) = self.control_contracts.get_mut(&control.topic) {
                    adopt_timing(&mut declared.timing_support, &control.timing_support);
                }
            }
            for procedure in &api.procedures {
                if let Some(declared) = self.procedure_contracts.get_mut(&procedure.name) {
                    adopt_timing(&mut declared.timing_support, &procedure.timing_support);
                }
            }
            for operation in &api.operations {
                if let Some(declared) = self.operation_contracts.get_mut(&operation.name) {
                    adopt_timing(&mut declared.timing_support, &operation.timing_support);
                }
            }
        }
        let undeclared = self.control_contracts.values_mut().map(|contract| &mut contract.timing_support)
            .chain(self.procedure_contracts.values_mut().map(|contract| &mut contract.timing_support))
            .chain(self.operation_contracts.values_mut().map(|contract| &mut contract.timing_support));
        for timing in undeclared {
            adopt_timing(timing, TimingSupport::None.as_str());
        }
        let mut issues = Vec::new();

        for api_contract in &api_contracts {
            validate_events(
                api_contract,
                &self.published_events,
                &self.subscribed_events,
                &mut issues,
            );
            validate_controls(api_contract, &self.control_contracts, &mut issues);
            validate_procedures(api_contract, &self.procedure_contracts, &mut issues);
            validate_operations(api_contract, &self.operation_contracts, &mut issues);
        }

        Ok(ContractValidationReport {
            api_contracts,
            components,
            issues,
        })
    }

    /// The request and answer types that are neither messages nor basic types,
    /// each with its place. Messages are checked when they are prepared.
    pub fn unknown_type_names(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut check = |kind: &str, name: &str, field: &str, type_name: &str| {
            let type_name = type_name.trim();
            if type_name.is_empty() {
                problems.push(format!("{kind} '{name}' {field} is empty"));
            } else if !is_known_type_name(type_name) {
                problems.push(format!("{kind} '{name}' {field} references unknown message type '{type_name}'"));
            }
        };
        for (name, contract) in &self.control_contracts {
            check("control", name, "request_type", &contract.request_type);
            check("control", name, "response_type", &contract.response_type);
        }
        for (name, contract) in &self.procedure_contracts {
            check("procedure", name, "request_type", &contract.request_type);
            check("procedure", name, "response_type", &contract.response_type);
        }
        for (name, contract) in &self.operation_contracts {
            check("operation", name, "request_type", &contract.request_type);
            check("operation", name, "feedback_type", &contract.feedback_type);
            check("operation", name, "result_type", &contract.result_type);
            check("operation", name, "state_type", &contract.state_type);
        }
        problems
    }

    pub fn registered_message_types(&self) -> Vec<String> {
        let mut references = Vec::new();
        references.extend(self.published_events.values().cloned());
        references.extend(self.subscribed_events.values().cloned());
        for contract in self.control_contracts.values() {
            references.extend([
                contract.request_type.clone(),
                contract.response_type.clone(),
            ]);
        }
        for contract in self.procedure_contracts.values() {
            references.extend([
                contract.request_type.clone(),
                contract.response_type.clone(),
            ]);
        }
        for contract in self.operation_contracts.values() {
            references.extend([
                contract.request_type.clone(),
                contract.feedback_type.clone(),
                contract.result_type.clone(),
                contract.state_type.clone(),
            ]);
        }
        references
    }
}

/// The word of a timing rule, empty while the code has not chosen one.
fn declared_timing(timing: Option<TimingSupport>) -> String {
    timing.map_or(String::new(), |timing| timing.as_str().into())
}

fn adopt_timing(declared: &mut String, contract: &str) {
    if declared.is_empty() {
        *declared = contract.to_string();
    }
}

fn validate_events(
    api_contract: &ApiContractSpec,
    published_events: &BTreeMap<String, String>,
    subscribed_events: &BTreeMap<String, String>,
    issues: &mut Vec<ValidationIssue>,
) {
    for event in &api_contract.events {
        let actual = if event.direction == "subscribe" {
            subscribed_events.get(&event.topic)
        } else {
            published_events.get(&event.topic)
        };
        if actual.is_none() {
            push_error(
                issues,
                api_contract,
                "missing_event",
                format!(
                    "missing required {} event '{}'",
                    event.direction, event.topic
                ),
            );
            continue;
        }
        if actual != Some(&event.type_name) {
            push_error(
                issues,
                api_contract,
                "event_type_mismatch",
                format!(
                    "event '{}' must use type '{}', found '{}'",
                    event.topic,
                    event.type_name,
                    actual.cloned().unwrap_or_default()
                ),
            );
        }
    }
}

fn validate_controls(
    api_contract: &ApiContractSpec,
    control_contracts: &BTreeMap<String, ControlContract>,
    issues: &mut Vec<ValidationIssue>,
) {
    for endpoint in &api_contract.controls {
        match control_contracts.get(&endpoint.topic) {
            Some(actual) => {
                if actual.request_type != endpoint.request {
                    push_error(
                        issues,
                        api_contract,
                        "control_request_type_mismatch",
                        format!(
                            "control endpoint '{}' request type must be '{}', found '{}'",
                            endpoint.topic, endpoint.request, actual.request_type
                        ),
                    );
                }
                if actual.response_type != endpoint.response {
                    push_error(
                        issues,
                        api_contract,
                        "control_response_type_mismatch",
                        format!(
                            "control endpoint '{}' response type must be '{}', found '{}'",
                            endpoint.topic, endpoint.response, actual.response_type
                        ),
                    );
                }
                if actual.timing_support != endpoint.timing_support {
                    push_error(
                        issues,
                        api_contract,
                        "control_timing_support_mismatch",
                        format!(
                            "control endpoint '{}' timing_support must be '{}', found '{}'",
                            endpoint.topic, endpoint.timing_support, actual.timing_support
                        ),
                    );
                }
            }
            None => push_error(
                issues,
                api_contract,
                "missing_control_endpoint",
                format!("missing required control endpoint '{}'", endpoint.topic),
            ),
        }
    }
}

fn validate_procedures(
    api_contract: &ApiContractSpec,
    procedure_contracts: &BTreeMap<String, ProcedureContract>,
    issues: &mut Vec<ValidationIssue>,
) {
    for procedure in &api_contract.procedures {
        match procedure_contracts.get(&procedure.name) {
            Some(actual) => {
                if actual.request_type != procedure.request {
                    push_error(
                        issues,
                        api_contract,
                        "procedure_request_type_mismatch",
                        format!(
                            "procedure '{}' request type must be '{}', found '{}'",
                            procedure.name, procedure.request, actual.request_type
                        ),
                    );
                }
                if actual.response_type != procedure.response {
                    push_error(
                        issues,
                        api_contract,
                        "procedure_response_type_mismatch",
                        format!(
                            "procedure '{}' response type must be '{}', found '{}'",
                            procedure.name, procedure.response, actual.response_type
                        ),
                    );
                }
                if actual.timing_support != procedure.timing_support {
                    push_error(
                        issues,
                        api_contract,
                        "procedure_timing_support_mismatch",
                        format!(
                            "procedure '{}' timing_support must be '{}', found '{}'",
                            procedure.name, procedure.timing_support, actual.timing_support
                        ),
                    );
                }
            }
            None => push_error(
                issues,
                api_contract,
                "missing_procedure",
                format!("missing required procedure '{}'", procedure.name),
            ),
        }
    }
}

fn validate_operations(
    api_contract: &ApiContractSpec,
    operation_contracts: &BTreeMap<String, OperationContract>,
    issues: &mut Vec<ValidationIssue>,
) {
    for operation in &api_contract.operations {
        match operation_contracts.get(&operation.name) {
            Some(actual) => {
                if actual.request_type != operation.request {
                    push_error(
                        issues,
                        api_contract,
                        "operation_request_type_mismatch",
                        format!(
                            "operation '{}' request type must be '{}', found '{}'",
                            operation.name, operation.request, actual.request_type
                        ),
                    );
                }
                if actual.feedback_type != operation.feedback {
                    push_error(
                        issues,
                        api_contract,
                        "operation_feedback_type_mismatch",
                        format!(
                            "operation '{}' feedback type must be '{}', found '{}'",
                            operation.name, operation.feedback, actual.feedback_type
                        ),
                    );
                }
                if actual.result_type != operation.result {
                    push_error(
                        issues,
                        api_contract,
                        "operation_result_type_mismatch",
                        format!(
                            "operation '{}' result type must be '{}', found '{}'",
                            operation.name, operation.result, actual.result_type
                        ),
                    );
                }
                let expected_state = operation
                    .state
                    .clone()
                    .unwrap_or_else(|| "string".to_string());
                if actual.state_type != expected_state {
                    push_error(
                        issues,
                        api_contract,
                        "operation_state_type_mismatch",
                        format!(
                            "operation '{}' state type must be '{}', found '{}'",
                            operation.name, expected_state, actual.state_type
                        ),
                    );
                }
                if actual.timing_support != operation.timing_support {
                    push_error(
                        issues,
                        api_contract,
                        "operation_timing_support_mismatch",
                        format!(
                            "operation '{}' timing_support must be '{}', found '{}'",
                            operation.name, operation.timing_support, actual.timing_support
                        ),
                    );
                }
            }
            None => push_error(
                issues,
                api_contract,
                "missing_operation",
                format!("missing required operation '{}'", operation.name),
            ),
        }
    }
}

fn push_error(
    issues: &mut Vec<ValidationIssue>,
    api_contract: &ApiContractSpec,
    code: &str,
    message: String,
) {
    issues.push(ValidationIssue {
        level: "error".to_string(),
        code: code.to_string(),
        message,
        api_id: api_contract.id.clone(),
    });
}

#[cfg(test)]
mod tests {
    use super::{DeclaredSubsystem, PreparedSchemaContext};

    #[test]
    fn validates_digital_gateway_component() {
        let mut subsystem = DeclaredSubsystem::default();
        subsystem
            .declare_api_contract("api.io.digital.input.v1")
            .declare_api_contract("api.io.digital.output.v1")
            .register_procedure(
                "get_digital_input",
                "msg.core.common.primitive.v1/UInt32Value",
                "msg.core.common.primitive.v1/BoolValue",
                None,
            )
            .register_procedure(
                "set_digital_output",
                "msg.core.common.primitive.v1/IndexedBoolValue",
                "msg.core.common.primitive.v1/BoolValue",
                None,
            )
            .register_procedure(
                "get_digital_output",
                "msg.core.common.primitive.v1/UInt32Value",
                "msg.core.common.primitive.v1/BoolValue",
                None,
            );
        let report = subsystem.validate(&PreparedSchemaContext::new(Some(vec![])).unwrap()).expect("report");
        assert!(report.ok());
        assert_eq!(report.components.len(), 0);
        assert_eq!(report.api_contracts.len(), 2);
    }
}
