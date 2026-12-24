use std::collections::BTreeMap;

use anyhow::Context;
use psy_ast::{DefaultVisitorContext, UncheckedType, VisitorContext};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// ABI types — the single source-of-truth ABI shape.
// ---------------------------------------------------------------------------

/// Top-level ABI shape emitted by the compiler.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Abi {
    pub schema_version: String,
    pub contract: AbiContract,
    pub types: Vec<AbiStructType>,
}

/// Contract-level metadata + state layout + methods.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiContract {
    pub name: String,
    pub state_tree_height: u16,
    pub state: Vec<AbiStateField>,
    /// Canonical, field-oriented storage manifest consumed by deployment and
    /// contract-update tooling. Hashes are computed downstream with the
    /// protocol hasher; the compiler owns declaration order, type shape, and
    /// physical slot ranges.
    pub state_layout: AbiStateLayout,
    pub methods: Vec<AbiMethod>,
}

/// Canonical storage manifest. Slot ranges include alignment padding and the
/// recursive storage footprint of every physical field, public or private.
/// The public `state` list is a filtered view of the same ranges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiStateLayout {
    pub layout_version: u16,
    pub encoding_version: u16,
    pub field_count: u64,
    pub slot_count: u64,
    pub fields: Vec<AbiLayoutField>,
    /// Deterministic, deduplicated jobs used by the prover to construct the
    /// recursive type-layout proof tree.
    pub type_proof_plan: AbiTypeProofPlan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiTypeProofPlan {
    pub protocol_version: u16,
    pub nodes: Vec<AbiTypeProofNode>,
    /// Node id for each top-level field, in field order.
    pub field_nodes: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiTypeProofNode {
    pub node_id: u32,
    /// Stable structural descriptor used for deterministic DAG deduplication.
    pub type_key: String,
    pub circuit_kind: AbiTypeProofCircuitKind,
    pub dependencies: Vec<u32>,
    /// The proving layer combines this material with the deployed circuit
    /// fingerprint; fingerprints intentionally do not come from source code.
    pub cache_key_material: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbiTypeProofCircuitKind {
    Primitive,
    FixedArray,
    FixedMap,
    Struct,
    Tuple,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiLayoutField {
    /// One-based position in the top-level layout tree.
    pub field_id: u64,
    pub name: String,
    #[serde(rename = "type")]
    pub ty: TypeRef,
    pub start_slot: u64,
    pub payload_offset: u64,
    pub slot_count: u64,
}

/// A state field with its absolute slot offset and felt footprint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiStateField {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: TypeRef,
    pub offset: usize,
    pub felt_size: usize,
    /// Omitted for public fields so previously published ABI stays valid.
    #[serde(default, skip_serializing_if = "FieldVisibility::is_public")]
    pub visibility: FieldVisibility,
}

/// A method with explicit compiler-owned metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiMethod {
    pub name: String,
    pub method_id: u32,
    pub state_mutability: StateMutability,
    pub inputs: Vec<AbiParam>,
    pub outputs: Vec<AbiParam>,
    pub input_felt_count: usize,
    pub output_felt_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm_type: Option<String>,
}

/// View vs. external mutability — replaces `is_view` heuristics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StateMutability {
    View,
    External,
}

/// A typed parameter (input or output).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiParam {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: TypeRef,
    pub felt_size: usize,
}

/// A named struct type entry in the `types[]` table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiStructType {
    pub kind: AbiTypeKind,
    pub name: String,
    pub felt_size: usize,
    pub fields: Vec<AbiStructField>,
}

/// Marker for the type-table entry kind.  Currently only `struct`, but
/// reserved for future `enum` / `alias` entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbiTypeKind {
    Struct,
}

/// A field within a `AbiStructType`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiStructField {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: TypeRef,
    pub offset_within_parent: usize,
    /// Storage footprint of the member. A map occupies `(capacity + 1) * 4`
    /// felts, the same width `compute_struct_layout` uses for its offset.
    pub felt_size: usize,
    #[serde(default, skip_serializing_if = "FieldVisibility::is_public")]
    pub visibility: FieldVisibility,
}

/// Recursive type reference — the type model used by state, params,
/// and struct fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TypeRef {
    Primitive {
        name: PrimitiveTypeName,
    },
    Struct {
        name: String,
    },
    Array {
        item: Box<TypeRef>,
        length: u64,
        item_felt_size: usize,
    },
    Map {
        map_kind: MapKind,
        key: Box<TypeRef>,
        value: Box<TypeRef>,
        capacity: usize,
        value_felt_size: usize,
        alignment_felts: u32,
    },
    Tuple {
        elements: Vec<TypeRef>,
    },
}

/// The set of primitive type names the compiler actually emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrimitiveTypeName {
    Felt,
    Bool,
    U32,
    U64,
    U128,
    U256,
    Hash,
}

/// Source-level map type family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MapKind {
    ContractHashMap,
    Map,
    NamespacedMap,
}

/// Whether a published field is part of the public ABI surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FieldVisibility {
    #[default]
    Public,
    Private,
}

impl FieldVisibility {
    pub fn is_public(&self) -> bool {
        matches!(self, FieldVisibility::Public)
    }
}

pub(crate) fn field_visibility(visibility: &psy_ast::Visibility) -> FieldVisibility {
    match visibility {
        psy_ast::Visibility::Public => FieldVisibility::Public,
        psy_ast::Visibility::Private => FieldVisibility::Private,
    }
}

impl Abi {
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Existing top-level fields and every previously declared struct type are
    /// immutable. New struct definitions are allowed only under new names and
    /// can be referenced by newly appended top-level fields.
    pub fn validate_layout_update_from(&self, old: &Self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.contract.name == old.contract.name,
            "contract identity cannot change during layout update"
        );
        anyhow::ensure!(
            self.contract.state_tree_height == old.contract.state_tree_height,
            "contract state tree height cannot change"
        );
        let old_by_name = index_struct_types(&old.types, "previous ABI")?;
        let new_by_name = index_struct_types(&self.types, "updated ABI")?;
        self.contract
            .state_layout
            .validate_append_only_with_definitions(&old.contract.state_layout, Some(&old_by_name), Some(&new_by_name))?;
        for (name, old_type) in old_by_name {
            let new_type = new_by_name
                .get(name)
                .with_context(|| format!("existing ABI type '{}' was removed", name))?;
            anyhow::ensure!(*new_type == old_type, "existing ABI type '{}' was modified", name);
        }
        Ok(())
    }
}

fn index_struct_types<'a>(types: &'a [AbiStructType], scope: &str) -> anyhow::Result<BTreeMap<&'a str, &'a AbiStructType>> {
    let mut by_name = BTreeMap::new();
    for struct_type in types {
        anyhow::ensure!(
            by_name.insert(struct_type.name.as_str(), struct_type).is_none(),
            "duplicate ABI struct type '{}' in {scope}",
            struct_type.name
        );
    }
    Ok(by_name)
}

fn fixed_map_alignment(alignment_felts: u32) -> anyhow::Result<u64> {
    anyhow::ensure!(
        (4..=65536).contains(&alignment_felts) && alignment_felts.is_power_of_two(),
        "invalid alignment {alignment_felts} for FixedMap: expected a power of two from 4 to 65536"
    );
    Ok(u64::from(alignment_felts))
}

fn alignment_for_type(
    ty: &TypeRef,
    definitions: &BTreeMap<&str, &AbiStructType>,
    visiting: &mut Vec<String>,
) -> anyhow::Result<u64> {
    let alignment = match ty {
        TypeRef::Primitive { .. } => 1,
        TypeRef::Map { alignment_felts, .. } => fixed_map_alignment(*alignment_felts)?,
        TypeRef::Array { item: element, .. } => alignment_for_type(element, definitions, visiting)?,
        TypeRef::Tuple { elements } => {
            let mut max_align = 1u64;
            for element in elements {
                max_align = max_align.max(alignment_for_type(element, definitions, visiting)?);
            }
            max_align
        }
        TypeRef::Struct { name } => {
            anyhow::ensure!(!visiting.contains(name), "recursive ABI struct '{name}' is not supported");
            let definition = definitions
                .get(name.as_str())
                .with_context(|| format!("ABI struct '{name}' not found"))?;
            visiting.push(name.clone());
            let mut max_align = 1u64;
            for member in &definition.fields {
                max_align = max_align.max(alignment_for_type(&member.ty, definitions, visiting)?);
            }
            visiting.pop();
            max_align
        }
    };
    anyhow::ensure!(alignment > 0 && alignment.is_power_of_two(), "invalid alignment {alignment}");
    Ok(alignment)
}

fn validated_field_alignment(
    field_name: &str,
    ty: &TypeRef,
    field_node: usize,
    node_has_map: &[bool],
    definitions: Option<&BTreeMap<&str, &AbiStructType>>,
) -> anyhow::Result<u64> {
    let alignment = if let Some(defs) = definitions {
        alignment_for_type(ty, defs, &mut Vec::new())
            .with_context(|| format!("state layout field '{}' has invalid alignment", field_name))?
    } else {
        match ty {
            TypeRef::Map { alignment_felts, .. } => fixed_map_alignment(*alignment_felts)?,
            _ if node_has_map.get(field_node).copied().unwrap_or(false) => 4,
            _ => 1,
        }
    };
    anyhow::ensure!(
        alignment > 0 && alignment.is_power_of_two(),
        "state layout field '{}' has invalid alignment",
        field_name
    );
    Ok(alignment)
}

impl AbiStateLayout {
    pub fn empty() -> Self {
        Self {
            layout_version: 1,
            encoding_version: 1,
            field_count: 0,
            slot_count: 0,
            fields: Vec::new(),
            type_proof_plan: AbiTypeProofPlan {
                protocol_version: 1,
                nodes: Vec::new(),
                field_nodes: Vec::new(),
            },
        }
    }

    /// Build the canonical manifest from every physical state field.
    ///
    /// `state` is the complete physical field list, public and private, in
    /// declaration order. Each field's `offset` is its physical payload start
    /// after preceding private fields, map alignment, and the recursive
    /// storage footprint. Private fields are not filtered out: dropping them
    /// leaves a gap the alignment check cannot explain.
    pub fn from_state_fields(state: &[AbiStateField], types: &[AbiStructType]) -> anyhow::Result<Self> {
        let definitions = index_struct_types(types, "ABI")?;
        let type_proof_plan = AbiTypeProofPlan::from_fields(state, types)?;
        let mut layout_frontier = 0u64;
        let fields = state
            .iter()
            .enumerate()
            .map(|(index, field)| {
                let payload_start = u64::try_from(field.offset).context("state field offset does not fit in u64")?;
                let payload_offset = payload_start.checked_sub(layout_frontier).with_context(|| {
                    format!("state field '{}' offset {payload_start} moves before frontier {layout_frontier}", field.name)
                })?;
                let felt_size = u64::try_from(field.felt_size).context("state field size does not fit in u64")?;
                let slot_count = payload_offset
                    .checked_add(felt_size)
                    .context("state layout field slot count overflow")?;
                let alignment = alignment_for_type(&field.ty, &definitions, &mut Vec::new())
                    .with_context(|| format!("state layout field '{}' has invalid alignment", field.name))?;
                let expected_payload_offset = (alignment - (layout_frontier % alignment)) % alignment;
                anyhow::ensure!(
                    payload_offset == expected_payload_offset,
                    "state layout field '{}' has incorrect alignment padding",
                    field.name
                );
                let result = AbiLayoutField {
                    field_id: index as u64 + 1,
                    name: field.name.clone(),
                    ty: field.ty.clone(),
                    start_slot: layout_frontier,
                    payload_offset,
                    slot_count,
                };
                layout_frontier = layout_frontier.checked_add(slot_count).context("state layout frontier overflow")?;
                Ok(result)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let layout = Self {
            layout_version: 1,
            encoding_version: 1,
            field_count: fields.len() as u64,
            slot_count: layout_frontier,
            fields,
            type_proof_plan,
        };
        layout.validate_with_definitions(Some(&definitions))?;
        Ok(layout)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        self.validate_with_definitions(None)
    }

    fn validate_with_definitions(&self, definitions: Option<&BTreeMap<&str, &AbiStructType>>) -> anyhow::Result<()> {
        anyhow::ensure!(self.layout_version == 1, "unsupported state layout version {}", self.layout_version);
        anyhow::ensure!(
            self.encoding_version == 1,
            "unsupported state layout encoding version {}",
            self.encoding_version
        );
        anyhow::ensure!(
            self.field_count == self.fields.len() as u64,
            "state layout field_count does not match fields length"
        );
        anyhow::ensure!(
            self.type_proof_plan.protocol_version == self.layout_version,
            "type proof plan protocol version does not match layout version"
        );
        anyhow::ensure!(
            self.type_proof_plan.field_nodes.len() == self.fields.len(),
            "type proof plan must contain one endpoint per field"
        );
        let mut node_has_map = Vec::with_capacity(self.type_proof_plan.nodes.len());
        for (index, node) in self.type_proof_plan.nodes.iter().enumerate() {
            anyhow::ensure!(node.node_id == index as u32, "type proof plan node ids must be contiguous");
            anyhow::ensure!(
                node.dependencies.iter().all(|dependency| *dependency < node.node_id),
                "type proof plan dependencies must precede their parent"
            );
            let has_map = node.circuit_kind == AbiTypeProofCircuitKind::FixedMap
                || node.dependencies.iter().any(|dependency| node_has_map[*dependency as usize]);
            node_has_map.push(has_map);
        }
        anyhow::ensure!(
            self.type_proof_plan
                .field_nodes
                .iter()
                .all(|node| (*node as usize) < self.type_proof_plan.nodes.len()),
            "type proof plan contains an invalid field endpoint"
        );
        let mut next_slot = 0u64;
        for (index, field) in self.fields.iter().enumerate() {
            anyhow::ensure!(
                field.field_id == index as u64 + 1,
                "state layout field ids must be contiguous and one-based"
            );
            anyhow::ensure!(field.slot_count > 0, "state layout field '{}' occupies zero slots", field.name);
            anyhow::ensure!(field.start_slot == next_slot, "state layout field '{}' is not contiguous", field.name);
            anyhow::ensure!(
                field.payload_offset < field.slot_count,
                "state layout field '{}' payload is outside its owned range",
                field.name
            );
            let field_node = self.type_proof_plan.field_nodes[index] as usize;
            let alignment = validated_field_alignment(&field.name, &field.ty, field_node, &node_has_map, definitions)?;
            let expected_payload_offset = (alignment - (field.start_slot % alignment)) % alignment;
            anyhow::ensure!(
                field.payload_offset == expected_payload_offset,
                "state layout field '{}' has incorrect alignment padding",
                field.name
            );
            next_slot = next_slot.checked_add(field.slot_count).context("state layout slot count overflow")?;
        }
        anyhow::ensure!(self.slot_count == next_slot, "state layout slot_count does not match field ranges");
        Ok(())
    }

    pub fn validate_append_only_from(&self, old: &Self) -> anyhow::Result<()> {
        self.validate_append_only_with_definitions(old, None, None)
    }

    fn validate_append_only_with_definitions(
        &self,
        old: &Self,
        old_definitions: Option<&BTreeMap<&str, &AbiStructType>>,
        new_definitions: Option<&BTreeMap<&str, &AbiStructType>>,
    ) -> anyhow::Result<()> {
        old.validate_with_definitions(old_definitions)?;
        self.validate_with_definitions(new_definitions)?;
        anyhow::ensure!(
            self.layout_version == old.layout_version && self.encoding_version == old.encoding_version,
            "state layout version or encoding cannot change"
        );
        anyhow::ensure!(self.fields.len() >= old.fields.len(), "state layout fields cannot be removed");
        anyhow::ensure!(
            self.fields[..old.fields.len()] == old.fields,
            "existing state layout fields were modified or reordered"
        );
        anyhow::ensure!(self.slot_count >= old.slot_count, "state layout slot count cannot decrease");
        Ok(())
    }
}

impl AbiTypeProofPlan {
    pub fn from_fields(fields: &[AbiStateField], types: &[AbiStructType]) -> anyhow::Result<Self> {
        let mut definitions = BTreeMap::new();
        for definition in types {
            anyhow::ensure!(
                definitions.insert(definition.name.as_str(), definition).is_none(),
                "duplicate ABI struct type '{}'",
                definition.name
            );
        }
        let mut by_key = BTreeMap::<String, u32>::new();
        let mut nodes = Vec::new();
        let mut visiting = Vec::new();
        let field_nodes = fields
            .iter()
            .map(|field| Self::intern_type(&field.ty, &definitions, &mut by_key, &mut nodes, &mut visiting))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self {
            protocol_version: 1,
            nodes,
            field_nodes,
        })
    }

    fn intern_type(
        ty: &TypeRef,
        definitions: &BTreeMap<&str, &AbiStructType>,
        by_key: &mut BTreeMap<String, u32>,
        nodes: &mut Vec<AbiTypeProofNode>,
        visiting: &mut Vec<String>,
    ) -> anyhow::Result<u32> {
        let (type_key, circuit_kind, dependencies) = match ty {
            TypeRef::Primitive { name } => (format!("primitive:{name:?}"), AbiTypeProofCircuitKind::Primitive, Vec::new()),
            TypeRef::Array { item, length, .. } => {
                let child = Self::intern_type(item, definitions, by_key, nodes, visiting)?;
                let child_key = &nodes[child as usize].type_key;
                (format!("array:{length}:{child_key}"), AbiTypeProofCircuitKind::FixedArray, vec![child])
            }
            TypeRef::Map {
                map_kind,
                key,
                value,
                capacity,
                alignment_felts,
                ..
            } => {
                fixed_map_alignment(*alignment_felts)?;
                let key_node = Self::intern_type(key, definitions, by_key, nodes, visiting)?;
                let value_node = Self::intern_type(value, definitions, by_key, nodes, visiting)?;
                (
                    format!(
                        "map:{map_kind:?}:{capacity}:{alignment_felts}:{}:{}",
                        nodes[key_node as usize].type_key, nodes[value_node as usize].type_key
                    ),
                    AbiTypeProofCircuitKind::FixedMap,
                    vec![key_node, value_node],
                )
            }
            TypeRef::Struct { name } => {
                anyhow::ensure!(!visiting.contains(name), "recursive ABI struct '{name}' is not supported");
                let definition = definitions
                    .get(name.as_str())
                    .with_context(|| format!("ABI struct '{name}' not found"))?;
                visiting.push(name.clone());
                let dependencies = definition
                    .fields
                    .iter()
                    .map(|member| Self::intern_type(&member.ty, definitions, by_key, nodes, visiting))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                visiting.pop();
                let member_keys = dependencies
                    .iter()
                    .map(|node| nodes[*node as usize].type_key.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                (format!("struct:{name}:[{member_keys}]"), AbiTypeProofCircuitKind::Struct, dependencies)
            }
            TypeRef::Tuple { elements } => {
                let dependencies = elements
                    .iter()
                    .map(|element| Self::intern_type(element, definitions, by_key, nodes, visiting))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                let element_keys = dependencies
                    .iter()
                    .map(|node| nodes[*node as usize].type_key.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                (format!("tuple:[{element_keys}]"), AbiTypeProofCircuitKind::Tuple, dependencies)
            }
        };
        if let Some(node_id) = by_key.get(&type_key) {
            return Ok(*node_id);
        }
        let node_id = u32::try_from(nodes.len()).context("type proof plan exceeds u32 node ids")?;
        nodes.push(AbiTypeProofNode {
            node_id,
            cache_key_material: format!("state-layout:v1:{circuit_kind:?}:{type_key}"),
            type_key: type_key.clone(),
            circuit_kind,
            dependencies,
        });
        by_key.insert(type_key, node_id);
        Ok(node_id)
    }
}

impl StateMutability {
    pub fn is_view(&self) -> bool {
        matches!(self, StateMutability::View)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TypeAbiSpec {
    Basic(String),
    Array {
        #[serde(rename = "type")]
        type_name: String,
        inner_type: String,
        length: u64,
    },
}
impl TypeAbiSpec {
    pub fn from_unchecked_type<F: Clone + From<u32> + std::fmt::Debug>(unchecked_type: &UncheckedType, ctx: &DefaultVisitorContext<F, ()>) -> Self {
        match unchecked_type {
            UncheckedType::Basic(identifier) => TypeAbiSpec::Basic(ctx.ident(*identifier).0.to_string()),
            UncheckedType::Array(element_type, size, _) => {
                let inner_type = match Self::from_unchecked_type(element_type, ctx) {
                    TypeAbiSpec::Basic(name) => name,
                    TypeAbiSpec::Array { inner_type, .. } => inner_type,
                };
                TypeAbiSpec::Array {
                    type_name: "Array".to_string(),
                    inner_type,
                    length: size.as_u64().unwrap_or(0),
                }
            }
            UncheckedType::Generic(identifier, _generics, _) => TypeAbiSpec::Basic(ctx.ident(*identifier).0.to_string()),
            UncheckedType::Path(path) => match super::AbiExtractor::new(String::new()).resolved_path_type(ctx, path) {
                Some(resolved) => Self::from_unchecked_type(resolved, ctx),
                None => TypeAbiSpec::Basic("unresolved".to_string()),
            },
            _ => TypeAbiSpec::Basic("unknown".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_abi() -> Abi {
        let state = vec![AbiStateField {
            name: "balances".to_string(),
            ty: TypeRef::Map {
                map_kind: MapKind::Map,
                key: Box::new(TypeRef::Primitive {
                    name: PrimitiveTypeName::Hash,
                }),
                value: Box::new(TypeRef::Array {
                    item: Box::new(TypeRef::Primitive {
                        name: PrimitiveTypeName::Felt,
                    }),
                    length: 2,
                    item_felt_size: 1,
                }),
                capacity: 128,
                value_felt_size: 2,
                alignment_felts: 4,
            },
            offset: 0,
            felt_size: 256,
            visibility: FieldVisibility::Public,
        }];
        let types = vec![AbiStructType {
            kind: AbiTypeKind::Struct,
            name: "Owner".to_string(),
            felt_size: 4,
            fields: vec![AbiStructField {
                name: "id".to_string(),
                ty: TypeRef::Primitive {
                    name: PrimitiveTypeName::Hash,
                },
                offset_within_parent: 0,
                felt_size: 4,
                visibility: FieldVisibility::Public,
            }],
        }];
        let state_layout = AbiStateLayout::from_state_fields(&state, &types).expect("sample layout");
        Abi {
            schema_version: "2.0.0".to_string(),
            contract: AbiContract {
                name: "Wallet".to_string(),
                state_tree_height: 7,
                state,
                state_layout,
                methods: vec![AbiMethod {
                    name: "balance".to_string(),
                    method_id: 3,
                    state_mutability: StateMutability::View,
                    inputs: vec![AbiParam {
                        name: "owner".to_string(),
                        ty: TypeRef::Struct { name: "Owner".to_string() },
                        felt_size: 4,
                    }],
                    outputs: vec![AbiParam {
                        name: "result".to_string(),
                        ty: TypeRef::Primitive {
                            name: PrimitiveTypeName::U32,
                        },
                        felt_size: 1,
                    }],
                    input_felt_count: 4,
                    output_felt_count: 1,
                    vm_type: None,
                }],
            },
            types,
        }
    }

    #[test]
    fn abi_json_round_trip_preserves_recursive_layout() {
        let abi = sample_abi();
        let json = abi.to_json().expect("sample ABI should serialize");
        let decoded: Abi = serde_json::from_str(&json).expect("serialized ABI should deserialize");

        assert_eq!(decoded, abi);
        assert!(json.contains("\"state_mutability\": \"view\""));
        assert!(!json.contains("vm_type"), "None vm_type must be omitted");
    }

    #[test]
    fn abi_enum_wire_names_are_stable() {
        assert_eq!(serde_json::to_string(&StateMutability::External).unwrap(), "\"external\"");
        assert_eq!(serde_json::to_string(&AbiTypeKind::Struct).unwrap(), "\"struct\"");
        assert_eq!(serde_json::to_string(&MapKind::ContractHashMap).unwrap(), "\"contract_hash_map\"");
        assert_eq!(serde_json::to_string(&MapKind::NamespacedMap).unwrap(), "\"namespaced_map\"");
        assert!(StateMutability::View.is_view());
        assert!(!StateMutability::External.is_view());
    }

    #[test]
    fn type_abi_spec_supports_both_wire_shapes() {
        let basic: TypeAbiSpec = serde_json::from_str("\"Felt\"").unwrap();
        assert_eq!(basic, TypeAbiSpec::Basic("Felt".to_string()));

        let array: TypeAbiSpec = serde_json::from_str(r#"{"type":"Array","inner_type":"Hash","length":8}"#).unwrap();
        assert_eq!(
            array,
            TypeAbiSpec::Array {
                type_name: "Array".to_string(),
                inner_type: "Hash".to_string(),
                length: 8,
            }
        );
    }

    #[test]
    fn duplicate_struct_names_are_rejected_in_layout_updates_and_proof_plans() {
        let old = sample_abi();
        let mut updated = old.clone();
        let mut altered_owner = old.types[0].clone();
        altered_owner.felt_size = 8;
        updated.types.push(altered_owner);

        let err = updated
            .validate_layout_update_from(&old)
            .expect_err("duplicate struct type names must be rejected during layout update");
        assert!(err.to_string().contains("duplicate ABI struct type 'Owner'"), "{err}");

        let plan_err = AbiTypeProofPlan::from_fields(&updated.contract.state, &updated.types)
            .expect_err("duplicate struct type names must be rejected in AbiTypeProofPlan");
        assert!(plan_err.to_string().contains("duplicate ABI struct type 'Owner'"), "{plan_err}");
    }

    #[test]
    fn type_proof_plan_supports_tuple_types() {
        let state = vec![AbiStateField {
            name: "pair".to_string(),
            ty: TypeRef::Tuple {
                elements: vec![
                    TypeRef::Primitive { name: PrimitiveTypeName::U32 },
                    TypeRef::Primitive { name: PrimitiveTypeName::Hash },
                ],
            },
            offset: 0,
            felt_size: 5,
            visibility: FieldVisibility::Public,
        }];
        let layout = AbiStateLayout::from_state_fields(&state, &[]).expect("tuple layout must be valid");
        assert_eq!(layout.type_proof_plan.field_nodes.len(), 1);
        let root = &layout.type_proof_plan.nodes[layout.type_proof_plan.field_nodes[0] as usize];
        assert_eq!(root.circuit_kind, AbiTypeProofCircuitKind::Tuple);
        assert_eq!(root.dependencies.len(), 2);
    }

    #[test]
    fn from_state_fields_and_validate_reject_layout_and_plan_violations() {
        let felt_field = |name: &str, offset: usize, felt_size: usize| AbiStateField {
            name: name.to_string(),
            ty: TypeRef::Primitive { name: PrimitiveTypeName::Felt },
            offset,
            felt_size,
            visibility: FieldVisibility::Public,
        };
        let bad_map = |name: &str, offset: usize, alignment_felts: u32| AbiStateField {
            name: name.to_string(),
            ty: TypeRef::Map {
                map_kind: MapKind::Map,
                key: Box::new(TypeRef::Primitive { name: PrimitiveTypeName::Felt }),
                value: Box::new(TypeRef::Primitive { name: PrimitiveTypeName::Felt }),
                capacity: 4,
                value_felt_size: 1,
                alignment_felts,
            },
            offset,
            felt_size: 20,
            visibility: FieldVisibility::Public,
        };

        assert!(AbiStateLayout::from_state_fields(&[felt_field("a", 0, 2), felt_field("b", 1, 1)], &[]).is_err());
        for alignment in [0, 1, 2, 3, 6, 1 << 17] {
            assert!(AbiStateLayout::from_state_fields(&[bad_map("m", 0, alignment)], &[]).is_err());
            let mut layout = AbiStateLayout::from_state_fields(&[bad_map("m", 0, 4)], &[]).unwrap();
            layout.fields[0].ty = bad_map("m", 0, alignment).ty;
            assert!(layout.validate().is_err());
        }
        for alignment in [4, 8, 1 << 16] {
            AbiStateLayout::from_state_fields(&[bad_map("m", 0, alignment)], &[]).unwrap().validate().unwrap();
        }
        assert!(AbiStateLayout::from_state_fields(&[felt_field("a", 0, 1), bad_map("m", 2, 4)], &[]).is_err());
        assert!(AbiStateLayout::from_state_fields(&[felt_field("a", usize::MAX, 1)], &[]).is_err());

        assert!(AbiStateLayout::empty().validate().is_ok());

        let base = AbiStateLayout::from_state_fields(&[felt_field("a", 0, 1), bad_map("m", 4, 4)], &[]).unwrap();

        let mut bad_layout_version = base.clone();
        bad_layout_version.layout_version = 2;
        assert!(bad_layout_version.validate().is_err());

        let mut bad_encoding = base.clone();
        bad_encoding.encoding_version = 2;
        assert!(bad_encoding.validate().is_err());

        let mut bad_field_count = base.clone();
        bad_field_count.field_count += 1;
        assert!(bad_field_count.validate().is_err());

        let mut bad_protocol = base.clone();
        bad_protocol.type_proof_plan.protocol_version = 2;
        assert!(bad_protocol.validate().is_err());

        let mut bad_endpoints = base.clone();
        bad_endpoints.type_proof_plan.field_nodes.pop();
        assert!(bad_endpoints.validate().is_err());

        let mut bad_node_id = base.clone();
        bad_node_id.type_proof_plan.nodes[0].node_id = 9;
        assert!(bad_node_id.validate().is_err());

        let mut forward_dep = base.clone();
        forward_dep.type_proof_plan.nodes[0].dependencies.push(1);
        assert!(forward_dep.validate().is_err());

        let mut invalid_endpoint = base.clone();
        invalid_endpoint.type_proof_plan.field_nodes[0] = 99;
        assert!(invalid_endpoint.validate().is_err());

        let mut bad_field_id = base.clone();
        bad_field_id.fields[0].field_id = 2;
        assert!(bad_field_id.validate().is_err());

        let mut zero_slot = base.clone();
        zero_slot.fields[0].slot_count = 0;
        zero_slot.slot_count -= 1;
        assert!(zero_slot.validate().is_err());

        let mut gap = base.clone();
        gap.fields[1].start_slot += 1;
        gap.slot_count += 1;
        assert!(gap.validate().is_err());

        let mut overlap = base.clone();
        overlap.fields[1].start_slot = 0;
        assert!(overlap.validate().is_err());

        let mut bad_payload = base.clone();
        bad_payload.fields[0].payload_offset = bad_payload.fields[0].slot_count;
        assert!(bad_payload.validate().is_err());

        let mut non_pow2_align = base.clone();
        if let TypeRef::Map { alignment_felts, .. } = &mut non_pow2_align.fields[1].ty {
            *alignment_felts = 3;
        }
        assert!(non_pow2_align.validate().is_err());

        let mut wrong_pad = base.clone();
        wrong_pad.fields[1].payload_offset = 1;
        assert!(wrong_pad.validate().is_err());

        let mut wrong_total = base.clone();
        wrong_total.slot_count -= 1;
        assert!(wrong_total.validate().is_err());
    }

    #[test]
    fn validate_append_only_and_layout_update_enforce_immutability() {
        let old = sample_abi();
        let mut new_owner_added = old.clone();
        let extra_struct = AbiStructType {
            kind: AbiTypeKind::Struct,
            name: "Extra".to_string(),
            felt_size: 2,
            fields: vec![AbiStructField {
                name: "x".to_string(),
                ty: TypeRef::Primitive { name: PrimitiveTypeName::U64 },
                offset_within_parent: 0,
                felt_size: 2,
                visibility: FieldVisibility::Public,
            }],
        };
        let mut expanded_state = old.contract.state.clone();
        expanded_state.push(AbiStateField {
            name: "extra".to_string(),
            ty: TypeRef::Struct { name: "Extra".to_string() },
            offset: 256,
            felt_size: 2,
            visibility: FieldVisibility::Public,
        });
        new_owner_added.types.push(extra_struct);
        new_owner_added.contract.state_layout =
            AbiStateLayout::from_state_fields(&expanded_state, &new_owner_added.types).unwrap();
        new_owner_added.contract.state = expanded_state;
        assert!(new_owner_added.validate_layout_update_from(&old).is_ok());

        let mut renamed = old.clone();
        renamed.contract.name = "Other".to_string();
        assert!(renamed.validate_layout_update_from(&old).is_err());

        let mut height_changed = old.clone();
        height_changed.contract.state_tree_height += 1;
        assert!(height_changed.validate_layout_update_from(&old).is_err());

        let mut dup_old = old.clone();
        dup_old.types.push(old.types[0].clone());
        assert!(old.validate_layout_update_from(&dup_old).is_err());

        let mut removed_type = old.clone();
        removed_type.types.clear();
        assert!(removed_type.validate_layout_update_from(&old).is_err());

        let mut mutated_type = old.clone();
        mutated_type.types[0].felt_size = 8;
        assert!(mutated_type.validate_layout_update_from(&old).is_err());

        let mut version_changed = old.contract.state_layout.clone();
        version_changed.layout_version = 2;
        assert!(version_changed.validate_append_only_from(&old.contract.state_layout).is_err());

        let mut encoding_changed = old.contract.state_layout.clone();
        encoding_changed.encoding_version = 2;
        assert!(encoding_changed.validate_append_only_from(&old.contract.state_layout).is_err());

        assert!(old.contract.state_layout.validate_append_only_from(&new_owner_added.contract.state_layout).is_err());

        let mut shrunk = old.contract.state_layout.clone();
        shrunk.slot_count -= 1;
        assert!(shrunk.validate_append_only_from(&old.contract.state_layout).is_err());

        let mut offset_changed = old.contract.state_layout.clone();
        offset_changed.fields[0].payload_offset = 1;
        offset_changed.fields[0].slot_count += 1;
        offset_changed.slot_count += 1;
        assert!(offset_changed.validate_append_only_from(&old.contract.state_layout).is_err());

        let mut size_changed = old.contract.state_layout.clone();
        size_changed.fields[0].slot_count += 1;
        size_changed.slot_count += 1;
        assert!(size_changed.validate_append_only_from(&old.contract.state_layout).is_err());

        let mut type_changed = old.contract.state_layout.clone();
        type_changed.fields[0].ty = TypeRef::Primitive { name: PrimitiveTypeName::U32 };
        assert!(type_changed.validate_append_only_from(&old.contract.state_layout).is_err());

        let two_fields = vec![
            AbiStateField {
                name: "first".to_string(),
                ty: TypeRef::Primitive { name: PrimitiveTypeName::Felt },
                offset: 0,
                felt_size: 1,
                visibility: FieldVisibility::Public,
            },
            AbiStateField {
                name: "second".to_string(),
                ty: TypeRef::Primitive { name: PrimitiveTypeName::U32 },
                offset: 1,
                felt_size: 1,
                visibility: FieldVisibility::Public,
            },
        ];
        let two_layout = AbiStateLayout::from_state_fields(&two_fields, &[]).unwrap();
        let reordered = AbiStateLayout::from_state_fields(&[
            AbiStateField { offset: 0, ..two_fields[1].clone() },
            AbiStateField { offset: 1, ..two_fields[0].clone() },
        ], &[]).unwrap();
        assert!(reordered.validate_append_only_from(&two_layout).is_err());

        let map_ty = TypeRef::Map {
            map_kind: MapKind::Map,
            key: Box::new(TypeRef::Primitive { name: PrimitiveTypeName::Felt }),
            value: Box::new(TypeRef::Primitive { name: PrimitiveTypeName::Felt }),
            capacity: 4,
            value_felt_size: 1,
            alignment_felts: 4,
        };
        let nested_holder = AbiStructType {
            kind: AbiTypeKind::Struct,
            name: "Holder".to_string(),
            felt_size: 20,
            fields: vec![AbiStructField {
                name: "m".to_string(),
                ty: map_ty.clone(),
                offset_within_parent: 0,
                felt_size: 20,
                visibility: FieldVisibility::Public,
            }],
        };
        let nested_state = vec![
            two_fields[0].clone(),
            AbiStateField {
                name: "arr".to_string(),
                ty: TypeRef::Array {
                    item: Box::new(TypeRef::Struct { name: "Holder".to_string() }),
                    length: 1,
                    item_felt_size: 20,
                },
                offset: 4,
                felt_size: 20,
                visibility: FieldVisibility::Public,
            },
            AbiStateField {
                name: "pair".to_string(),
                ty: TypeRef::Tuple { elements: vec![TypeRef::Primitive { name: PrimitiveTypeName::Felt }, map_ty] },
                offset: 24,
                felt_size: 21,
                visibility: FieldVisibility::Public,
            },
        ];
        let nested_layout = AbiStateLayout::from_state_fields(&nested_state, &[nested_holder]).unwrap();
        assert!(nested_layout.validate().is_ok());
        assert_eq!(nested_layout.fields[1].payload_offset, 3);
        let cycle_struct = AbiStructType {
            kind: AbiTypeKind::Struct,
            name: "Loop".to_string(),
            felt_size: 0,
            fields: vec![AbiStructField {
                name: "self_ref".to_string(),
                ty: TypeRef::Struct { name: "Loop".to_string() },
                offset_within_parent: 0,
                felt_size: 0,
                visibility: FieldVisibility::Public,
            }],
        };
        let cycle_types = [cycle_struct];
        let defs = index_struct_types(&cycle_types, "test").unwrap();
        assert!(alignment_for_type(&TypeRef::Struct { name: "Loop".to_string() }, &defs, &mut Vec::new()).is_err());
    }
}

#[cfg(test)]
mod type_spec_tests {
    use psy_ast::{ConstValue, Identifier, Location, PathNode, Program};

    use super::*;

    fn ident<F: Clone + From<u32>>(program: &mut Program<F>, name: &str) -> Identifier {
        Identifier::new(program.interner.intern_ident(name), Location::default())
    }

    #[test]
    fn from_unchecked_type_covers_every_classified_shape() {
        let mut program = Program::<u32>::new();
        let felt = ident(&mut program, "Felt");
        let index_map = ident(&mut program, "IndexMap");
        let owner = ident(&mut program, "Owner");
        let ctx = &mut DefaultVisitorContext::<u32, ()>::new(&mut program);

        // Basic identifiers map to their plain name.
        let basic = UncheckedType::Basic(felt);
        assert!(matches!(TypeAbiSpec::from_unchecked_type(&basic, ctx), TypeAbiSpec::Basic(name) if name == "Felt"));

        // Arrays record the innermost element type and their length.
        let array = UncheckedType::Array(Box::new(basic.clone()), ConstValue::U32(3), Location::default());
        match TypeAbiSpec::from_unchecked_type(&array, ctx) {
            TypeAbiSpec::Array { type_name, inner_type, length } => {
                assert_eq!((type_name.as_str(), inner_type.as_str(), length), ("Array", "Felt", 3));
            }
            other => panic!("expected array spec, got {other:?}"),
        }

        // Nested arrays keep the innermost element type with the outer length.
        let nested = UncheckedType::Array(Box::new(array), ConstValue::U32(5), Location::default());
        match TypeAbiSpec::from_unchecked_type(&nested, ctx) {
            TypeAbiSpec::Array { inner_type, length, .. } => {
                assert_eq!((inner_type.as_str(), length), ("Felt", 5));
            }
            other => panic!("expected nested array spec, got {other:?}"),
        }

        // Generic types surface only the outer name.
        let generic = UncheckedType::Generic(index_map, vec![basic], Location::default());
        assert!(matches!(TypeAbiSpec::from_unchecked_type(&generic, ctx), TypeAbiSpec::Basic(name) if name == "IndexMap"));

        // Paths classify by their target.
        let path = UncheckedType::Path(Box::new(PathNode::from_target(UncheckedType::Basic(owner))));
        assert!(matches!(TypeAbiSpec::from_unchecked_type(&path, ctx), TypeAbiSpec::Basic(name) if name == "Owner"));

        let unresolved_path = UncheckedType::Path(Box::new(PathNode {
            root: Some(UncheckedType::Basic(owner)),
            segments: vec![],
            target: UncheckedType::Basic(felt),
            is_ty: true,
            location: Location::default(),
        }));
        assert!(matches!(
            TypeAbiSpec::from_unchecked_type(&unresolved_path, ctx),
            TypeAbiSpec::Basic(name) if name == "unresolved"
        ));

        // Everything else falls back to "unknown".
        let tuple = UncheckedType::Tuple(vec![], Location::default());
        assert!(matches!(TypeAbiSpec::from_unchecked_type(&tuple, ctx), TypeAbiSpec::Basic(name) if name == "unknown"));
        let unknown = UncheckedType::Const(ConstValue::Bool(true), Location::default());
        assert!(matches!(TypeAbiSpec::from_unchecked_type(&unknown, ctx), TypeAbiSpec::Basic(name) if name == "unknown"));
        assert!(matches!(
            TypeAbiSpec::from_unchecked_type(&UncheckedType::Unknown, ctx),
            TypeAbiSpec::Basic(name) if name == "unknown"
        ));
    }
}
