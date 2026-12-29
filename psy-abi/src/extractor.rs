use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Debug,
};

use psy_ast::{
    AttrNode, ConstValue, DefId, DefaultVisitorContext, DefinitionNode, ExprNode, FunctionNode, Identifier, Program, StructField,
    StructNode, UncheckedType, ValueNode, Visibility, VisitorContext,
};

use crate::{
    field_visibility, Abi, AbiContract, AbiMethod, AbiParam, AbiStateField, AbiStateLayout, AbiStructField, AbiStructType, AbiTypeKind, MapKind,
    PrimitiveTypeName, StateMutability, TypeRef,
};

#[derive(Clone)]
struct StructFieldLayout {
    pub offset: usize,
}

#[derive(Clone)]
struct StructLayout {
    felt_size: usize,
    fields: Vec<StructFieldLayout>,
}

pub struct AbiExtractor {
    pub contract_name: String,
}

impl AbiExtractor {
    pub fn new(contract_name: String) -> Self {
        Self { contract_name }
    }
    /// Extract the ABI from the same checked program.
    ///
    /// `state_tree_height` is computed once at the build step via
    /// [`compute_state_tree_height`](Self::compute_state_tree_height) and
    /// passed in here; `method_metadata` comes from the compiler pipeline.
    pub fn extract_abi<F: Clone + From<u32> + Debug>(
        &self,
        program: &mut Program<F>,
        state_tree_height: u16,
        method_metadata: &HashMap<String, (u32, bool)>,
    ) -> Result<Abi, psy_common::Error> {
        let ctx = DefaultVisitorContext::<F, ()>::new(program);
        let contract_struct = self.find_contract_struct(&ctx);
        let contract_name = ctx.program().compiled_contract_definition.and_then(|id| ctx.definition(id).as_struct()).or(contract_struct)
            .map(|struct_node| ctx.ident(struct_node.name).0.to_string())
            .unwrap_or_else(|| self.contract_name.clone());

        let struct_nodes = self.collect_struct_nodes(&ctx)?;
        let struct_layouts = self.compute_struct_layouts(&ctx, &struct_nodes)?;

        // --- Build the type table (non-contract structs only) ---
        let mut types: Vec<AbiStructType> = Vec::new();
        for (name, struct_node) in &struct_nodes {
            if self.is_internal_type(name, struct_node) || contract_struct.is_some_and(|node| std::ptr::eq(node, *struct_node)) {
                continue;
            }
            let layout = struct_layouts.get(name).cloned().unwrap_or(StructLayout {
                felt_size: 0,
                fields: vec![],
            });
            let fields = struct_node
                .fields
                .iter()
                .enumerate()
                .map(|(field_idx, (fname, field))| {
                    let felt_size = self.state_felt_size_for_type(
                        &ctx,
                        &field.ty,
                        &struct_nodes,
                        &mut struct_layouts.clone(),
                        &mut HashSet::new(),
                        &mut HashSet::new(),
                    )?;
                    Ok(AbiStructField {
                        name: ctx.ident(*fname).0.to_string(),
                        ty: self.unchecked_type_to_typeref(&ctx, &field.ty, &mut HashSet::new())?,
                        offset_within_parent: layout.fields.get(field_idx).map(|f| f.offset).unwrap_or(0),
                        felt_size,
                        visibility: field_visibility(&field.visibility),
                    })
                })
                .collect::<Result<Vec<_>, psy_common::Error>>()?;
            types.push(AbiStructType {
                kind: AbiTypeKind::Struct,
                name: name.clone(),
                felt_size: layout.felt_size,
                fields,
            });
        }

        // --- Build state layout ---
        // `total_virtual_felts` is a byproduct of the field walk; the authoritative
        // height is computed at the build step (see `compute_state_tree_height`).
        // The public `state` list stays filtered, but the canonical manifest keeps
        // every physical field, including private prefix, interleaved, and trailing
        // storage, plus map alignment and the recursive storage footprint.
        let (state, manifest, _total_virtual_felts) = match contract_struct {
            Some(sn) => self.extract_canonical_state(&ctx, sn, &struct_nodes, &struct_layouts)?,
            None => (Vec::new(), Vec::new(), 0),
        };
        let state_layout = AbiStateLayout::from_state_fields(&manifest, &types).map_err(|error| psy_common::Error::Message(error.to_string()))?;

        // --- Build methods ---
        let methods = self.extract_canonical_methods(&ctx, &struct_layouts, method_metadata)?;

        Ok(Abi {
            schema_version: "2.0.0".to_string(),
            contract: AbiContract {
                name: contract_name,
                state_tree_height,
                state,
                state_layout,
                methods,
            },
            types,
        })
    }

    /// Compute the contract state-tree height from the storage layout.
    ///
    /// This mirrors the computation done inside
    /// [`extract_abi`](Self::extract_abi) so callers that need the height
    /// independently (e.g. to build a contract-code artifact) stay
    /// consistent with the emitted ABI.
    ///
    /// Each state-tree leaf packs four felts, so the height is
    /// `ceil(log2(ceil(total_felts / 4)))` (min 4), where `total_felts` is the
    /// contract's total state felt footprint. It is intentionally *not* derived
    /// from the compiled circuits' `state_commands`: those carry circuit
    /// wire ids, not slot magnitudes, and would silently underestimate
    /// contracts with large dynamically-indexed arrays (e.g. `[T;
    /// 16_777_216]`).
    pub fn compute_state_tree_height<F: Clone + From<u32> + Debug>(
        &self,
        program: &mut Program<F>,
    ) -> Result<u16, psy_common::Error> {
        let ctx = DefaultVisitorContext::<F, ()>::new(program);
        let contract_struct = self.find_contract_struct(&ctx);
        let struct_nodes = self.collect_struct_nodes(&ctx)?;
        let struct_layouts = self.compute_struct_layouts(&ctx, &struct_nodes)?;
        let total_virtual_felts = match contract_struct {
            Some(sn) => self.extract_canonical_state(&ctx, sn, &struct_nodes, &struct_layouts)?.2,
            None => 0,
        };
        Ok(state_tree_height_for_total_felts(total_virtual_felts))
    }

    /// Contiguous felt ranges available to positional state proofs. Reserve
    /// entire leaves for map-bearing fields, including private fields.
    pub fn positional_state_ranges<F: Clone + From<u32> + Debug>(
        &self,
        program: &mut Program<F>,
        contract: DefId,
    ) -> Result<Vec<std::ops::Range<u64>>, psy_common::Error> {
        let ctx = DefaultVisitorContext::<F, ()>::new(program);
        let node = ctx.program().abi_definition(contract).as_struct()
            .ok_or_else(|| psy_common::Error::Message("expected contract storage".into()))?;
        let nodes = self.collect_struct_nodes(&ctx)?;
        let layouts = self.compute_struct_layouts(&ctx, &nodes)?;
        let (_, fields, total) = self.extract_canonical_state(&ctx, node, &nodes, &layouts)?;
        let capacity = 4u64.checked_shl(state_tree_height_for_total_felts(total) as u32)
            .filter(|n| *n != 0)
            .ok_or_else(|| psy_common::Error::Message("state tree capacity overflow".into()))?;
        let mut ranges = Vec::new();
        let mut start = 0;
        for ((_, field), layout) in node.fields.iter().zip(fields) {
            if self.type_is_map_bearing(&ctx, &field.ty, &nodes, &mut HashSet::new(), &mut HashSet::new())? {
                let end = layout.offset as u64 / 4 * 4;
                if start < end {
                    ranges.push(start..end);
                }
                start = ((layout.offset + layout.felt_size) as u64).next_multiple_of(4);
            }
        }
        if start < capacity {
            ranges.push(start..capacity);
        }
        Ok(ranges)
    }

    pub fn extract_contract_abi<F: Clone + From<u32> + Debug, I, S>(
        &self,
        program: &mut Program<F>,
        methods: I,
    ) -> Result<Abi, psy_common::Error>
    where
        I: IntoIterator<Item = (S, u32, bool)>,
        S: Into<String>,
    {
        let state_tree_height = self.compute_state_tree_height(program)?;
        let method_metadata: HashMap<String, (u32, bool)> = methods
            .into_iter()
            .map(|(name, method_id, is_view)| (name.into(), (method_id, is_view)))
            .collect();
        self.extract_abi(program, state_tree_height, &method_metadata)
    }

    /// Convert an `UncheckedType` into a `TypeRef`.
    fn unchecked_type_to_typeref<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        ty: &UncheckedType,
        visiting_aliases: &mut HashSet<String>,
    ) -> Result<TypeRef, psy_common::Error> {
        match ty {
            UncheckedType::Basic(identifier) => {
                let name = ctx.ident(*identifier).0.to_string();
                self.named_type_to_typeref(&name, ctx, visiting_aliases)
            }
            UncheckedType::Path(path) => match self.resolved_path_type(ctx, path) {
                Some(resolved) => self.unchecked_type_to_typeref(ctx, resolved, visiting_aliases),
                None => Ok(TypeRef::Struct { name: "unresolved".into() }),
            },
            UncheckedType::Array(inner, size, _) => {
                let struct_nodes = self.collect_struct_nodes(ctx)?;
                let mut layouts = self.compute_struct_layouts(ctx, &struct_nodes)?;
                let element = self.unchecked_type_to_typeref(ctx, inner, visiting_aliases)?;
                let item_felt_size = self.felt_size_for_type(
                    ctx,
                    inner,
                    &struct_nodes,
                    &mut layouts,
                    visiting_aliases,
                    &mut HashSet::new(),
                )?;
                Ok(TypeRef::Array {
                    item: Box::new(element),
                    length: size.as_u64().unwrap_or(0),
                    item_felt_size,
                })
            }
            UncheckedType::Generic(identifier, generics, _) => {
                let type_name = ctx.ident(*identifier).0.as_str();
                if let Some((map_kind, key, value, capacity)) =
                    self.extract_canonical_map_info(ctx, type_name, generics, visiting_aliases)?
                {
                    let struct_nodes = self.collect_struct_nodes(ctx)?;
                    let mut layouts = self.compute_struct_layouts(ctx, &struct_nodes)?;
                    let value_felt_size = self.felt_size_for_type(
                        ctx,
                        &generics[1],
                        &struct_nodes,
                        &mut layouts,
                        visiting_aliases,
                        &mut HashSet::new(),
                    )?;
                    return Ok(TypeRef::Map {
                        map_kind,
                        key: Box::new(key),
                        value: Box::new(value),
                        capacity,
                        value_felt_size,
                        alignment_felts: 4,
                    });
                }
                self.named_type_to_typeref(type_name, ctx, visiting_aliases)
            }
            UncheckedType::Tuple(elements, _) => {
                let elements = elements
                    .iter()
                    .map(|element| self.unchecked_type_to_typeref(ctx, element, visiting_aliases))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(TypeRef::Tuple { elements })
            }
            _ => Ok(TypeRef::Primitive {
                name: PrimitiveTypeName::Felt,
            }),
        }
    }

    /// Map a named type to a `TypeRef` — primitives, structs, or unknown (Felt fallback).
    fn named_type_to_typeref<F: Clone + From<u32> + Debug>(
        &self,
        name: &str,
        ctx: &DefaultVisitorContext<F, ()>,
        visiting_aliases: &mut HashSet<String>,
    ) -> Result<TypeRef, psy_common::Error> {
        if let Some(target) = self.type_alias_target(ctx, name) {
            if !visiting_aliases.insert(name.to_string()) {
                return Err(psy_common::Error::Message(format!("cyclic type alias '{name}'")));
            }
            let resolved = self.unchecked_type_to_typeref(ctx, target, visiting_aliases);
            visiting_aliases.remove(name);
            return resolved;
        }

        Ok(match name {
            "Felt" => TypeRef::Primitive { name: PrimitiveTypeName::Felt },
            "Bool" | "bool" => TypeRef::Primitive { name: PrimitiveTypeName::Bool },
            "u32" => TypeRef::Primitive { name: PrimitiveTypeName::U32 },
            "u64" => TypeRef::Primitive { name: PrimitiveTypeName::U64 },
            "u128" => TypeRef::Primitive { name: PrimitiveTypeName::U128 },
            "u256" => TypeRef::Primitive { name: PrimitiveTypeName::U256 },
            "Hash" => TypeRef::Primitive { name: PrimitiveTypeName::Hash },
            other => {
                // If it's a known struct, reference it
                TypeRef::Struct { name: other.to_string() }
            }
        })
    }

    /// Extract map info as `TypeRef`s.
    fn extract_canonical_map_info<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        type_name: &str,
        generics: &[UncheckedType],
        visiting_aliases: &mut HashSet<String>,
    ) -> Result<Option<(MapKind, TypeRef, TypeRef, usize)>, psy_common::Error> {
        let map_kind = match type_name {
            "ContractHashMap" => MapKind::ContractHashMap,
            "Map" => MapKind::Map,
            "NamespacedMap" => MapKind::NamespacedMap,
            _ => return Ok(None),
        };
        if generics.len() < 3 {
            return Ok(None);
        }
        let key = self.unchecked_type_to_typeref(ctx, &generics[0], visiting_aliases)?;
        let value = self.unchecked_type_to_typeref(ctx, &generics[1], visiting_aliases)?;
        let capacity = self.const_len_from_type(ctx, &generics[2]).ok_or_else(|| {
            psy_common::Error::Message(format!(
                "unresolved or ambiguous map capacity '{}'",
                self.stringify_unchecked_type(ctx, &generics[2])
            ))
        })?;
        Ok(Some((map_kind, key, value, capacity)))
    }

    /// Build state fields from the contract struct.
    ///
    /// Returns `(public_fields, manifest_fields, total_virtual_felts)`.
    /// `manifest_fields` lists every physical field; `public_fields` is that
    /// list with private fields removed. `total_virtual_felts` is the running
    /// offset accumulated over all state fields (including private fields and
    /// the IMT-map aligned region) — the contract's total felt footprint,
    /// used to size the state tree height.
    fn extract_canonical_state<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        contract_struct: &StructNode,
        struct_nodes: &BTreeMap<String, &StructNode>,
        struct_layouts: &HashMap<String, StructLayout>,
    ) -> Result<(Vec<AbiStateField>, Vec<AbiStateField>, usize), psy_common::Error> {
        let mut offset = 0usize;
        let mut public_fields = Vec::new();
        let mut manifest_fields = Vec::new();

        for (field_name, field) in &contract_struct.fields {
            let ty = self.unchecked_type_to_typeref(ctx, &field.ty, &mut HashSet::new())?;
            let (felt_size, is_map) = self.canonical_felt_size_and_is_map(ctx, &field.ty, struct_nodes, struct_layouts)?;
            let aligned = if is_map {
                let padding = (4 - (offset % 4)) % 4;
                offset
                    .checked_add(padding)
                    .ok_or_else(|| psy_common::Error::Message("state field alignment offset overflow".into()))?
            } else {
                offset
            };
            let state_field = AbiStateField {
                name: ctx.ident(*field_name).0.to_string(),
                ty,
                offset: aligned,
                felt_size,
                visibility: field_visibility(&field.visibility),
            };
            manifest_fields.push(state_field.clone());
            if Self::is_public(&field.visibility) {
                public_fields.push(state_field);
            }
            offset = aligned
                .checked_add(felt_size)
                .ok_or_else(|| psy_common::Error::Message("state field offset overflow".into()))?;
        }

        Ok((public_fields, manifest_fields, offset))
    }

    fn extract_canonical_methods<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        struct_layouts: &HashMap<String, StructLayout>,
        method_metadata: &HashMap<String, (u32, bool)>,
    ) -> Result<Vec<AbiMethod>, psy_common::Error> {
        let struct_nodes = self.collect_struct_nodes(ctx)?;
        let mut methods = Vec::with_capacity(method_metadata.len());
        for &definition in &ctx.program().compiled_method_definitions {
            let function = ctx.program().abi_definition(definition).as_function()
                .ok_or_else(|| psy_common::Error::Message("compiled method declaration is not a function".into()))?;
            let name = ctx.ident(function.name);
            if let Some(&(method_id, is_view)) = method_metadata.get(name.0.as_str()) {
                let method = self.function_to_canonical_method(ctx, function, method_id, is_view, &struct_nodes, struct_layouts)?;
                if let Some(&(inputs, outputs)) = ctx.program().compiled_method_widths.get(name.0.as_str()) {
                    if (method.input_felt_count, method.output_felt_count) != (inputs, outputs) {
                        return Err(psy_common::Error::Message(format!(
                            "ABI width mismatch for {name}: ABI ({}, {}), circuit ({inputs}, {outputs})",
                            method.input_felt_count, method.output_felt_count
                        )));
                    }
                }
                methods.push(method);
            }
        }
        if methods.len() != method_metadata.len() {
            return Err(psy_common::Error::Message("ABI method metadata does not match compiled declarations".into()));
        }
        methods.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(methods)
    }

    /// Convert a `FunctionNode` into a `AbiMethod`.
    fn function_to_canonical_method<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        function: &FunctionNode,
        method_id: u32,
        is_view: bool,
        struct_nodes: &BTreeMap<String, &StructNode>,
        struct_layouts: &HashMap<String, StructLayout>,
    ) -> Result<AbiMethod, psy_common::Error> {
        let inputs: Vec<AbiParam> = function
            .parameters
            .iter()
            .filter(|param| ctx.ident(param.name).0.as_str() != "self")
            .map(|param| {
                let felt_size = self.felt_size_for_type(
                    ctx,
                    &param.ty,
                    struct_nodes,
                    &mut struct_layouts.clone(),
                    &mut HashSet::new(),
                    &mut HashSet::new(),
                )?;
                Ok(AbiParam {
                    name: ctx.ident(param.name).0.to_string(),
                    ty: self.unchecked_type_to_typeref(ctx, &param.ty, &mut HashSet::new())?,
                    felt_size,
                })
            })
            .collect::<Result<Vec<_>, psy_common::Error>>()?;

        let input_felt_count: usize = inputs.iter().try_fold(0usize, |acc, param| {
            acc.checked_add(param.felt_size)
                .ok_or_else(|| psy_common::Error::Message("method input felt count overflow".into()))
        })?;

        // Outputs — extract from the function's return_type.
        let outputs: Vec<AbiParam> = match function.return_type.as_ref() {
            Some(rt) => {
                let felt_size = self.felt_size_for_type(
                    ctx,
                    rt,
                    struct_nodes,
                    &mut struct_layouts.clone(),
                    &mut HashSet::new(),
                    &mut HashSet::new(),
                )?;
                vec![AbiParam {
                    name: "return".to_string(),
                    ty: self.unchecked_type_to_typeref(ctx, rt, &mut HashSet::new())?,
                    felt_size,
                }]
            }
            None => Vec::new(),
        };
        let output_felt_count: usize = outputs.iter().try_fold(0usize, |acc, param| {
            acc.checked_add(param.felt_size)
                .ok_or_else(|| psy_common::Error::Message("method output felt count overflow".into()))
        })?;

        Ok(AbiMethod {
            name: ctx.ident(function.name).0.to_string(),
            method_id,
            state_mutability: if is_view { StateMutability::View } else { StateMutability::External },
            inputs,
            outputs,
            input_felt_count,
            output_felt_count,
            vm_type: None,
        })
    }

    fn is_public(visibility: &Visibility) -> bool {
        matches!(visibility, Visibility::Public)
    }

    fn is_internal_type(&self, type_name: &str, struct_node: &StructNode) -> bool {
        if struct_node.is_generated {
            return true;
        }
        matches!(
            type_name,
            "ContractMetadata" | "StorageRef" | "ArrayRef" | "MapRef" | "NamespacedMapRef"
        )
    }

    fn is_internal_function(&self, function_name: &str) -> bool {
        // Filter out internal functions that shouldn't appear in the ABI
        matches!(function_name, "new" | "get" | "set")
    }

    fn has_contract_attr<F: Clone + From<u32> + Debug>(&self, struct_node: &StructNode, ctx: &DefaultVisitorContext<F, ()>) -> bool {
        struct_node.attrs.iter().any(|attr| {
            let attr_name = ctx.ident(attr.name).0.as_str();
            attr_name == "contract" || attr_name == "storage"
        })
    }

    fn find_contract_struct<'a, F: Clone + From<u32> + Debug>(&self, ctx: &'a DefaultVisitorContext<F, ()>) -> Option<&'a StructNode> {
        if let Some(id) = ctx.program().compiled_contract_definition {
            return ctx.program().abi_definition(id).as_struct();
        }
        for i in 0..ctx.program().defs.len() {
            let def_id = DefId::from(i);
            let Some(struct_node) = ctx.program().abi_definition(def_id).as_struct() else {
                continue;
            };
            if ctx.ident(struct_node.name).0 == self.contract_name && self.has_contract_attr(struct_node, ctx) {
                return Some(struct_node);
            }
        }
        None
    }

    fn collect_struct_nodes<'a, F: Clone + From<u32> + Debug>(
        &self,
        ctx: &'a DefaultVisitorContext<F, ()>,
    ) -> Result<BTreeMap<String, &'a StructNode>, psy_common::Error> {
        let mut structs: BTreeMap<String, &'a StructNode> = BTreeMap::new();
        for i in 0..ctx.program().defs.len() {
            let def_id = DefId::from(i);
            if let Some(struct_node) = ctx.program().abi_definition(def_id).as_struct() {
                let name = ctx.ident(struct_node.name).0.to_string();
                if let Some(existing) = structs.insert(name.clone(), struct_node) {
                    if !self.is_internal_type(&name, existing) || !self.is_internal_type(&name, struct_node) {
                        return Err(psy_common::Error::Message(format!("duplicate struct name '{name}'")));
                    }
                }
            }
        }
        for node in ctx.program().abi_struct_instances.values() {
            let name = ctx.ident(node.name).0.to_string();
            if let Some(existing) = structs.insert(name.clone(), node) {
                if !self.is_internal_type(&name, existing) || !self.is_internal_type(&name, node) {
                    return Err(psy_common::Error::Message(format!("duplicate struct name '{name}'")));
                }
            }
        }
        Ok(structs)
    }

    fn type_alias_target<'a, F: Clone + From<u32> + Debug>(
        &self,
        ctx: &'a DefaultVisitorContext<F, ()>,
        name: &str,
    ) -> Option<&'a UncheckedType> {
        for i in 0..ctx.program().defs.len() {
            let def_id = DefId::from(i);
            let Some(alias) = ctx.program().abi_definition(def_id).as_type_alias() else {
                continue;
            };
            if ctx.ident(alias.name.id).0 == name {
                return Some(&alias.ty);
            }
        }
        None
    }

    /// A rooted path denotes its associated type. A path with no root keeps
    /// its target. `None` is a missing or ambiguous member.
    pub(crate) fn resolved_path_type<'a, F: Clone + From<u32> + Debug>(
        &self,
        ctx: &'a DefaultVisitorContext<F, ()>,
        path: &'a psy_ast::PathNode,
    ) -> Option<&'a UncheckedType> {
        let Some(root) = path.root.as_ref() else {
            return Some(&path.target);
        };
        let mut seen = HashSet::new();
        seen.insert(format!("{root:?}"));
        let mut current = root;
        for member in path.segments.iter().chain(std::iter::once(&path.target)) {
            let member_name = member.as_basic().map(|ident| ctx.ident(ident.id).0.to_string())?;
            current = self.associated_type_of(ctx, current, &member_name)?;
            if !seen.insert(format!("{current:?}")) {
                return None;
            }
        }
        Some(current)
    }


    fn associated_type_of<'a, F: Clone + From<u32> + Debug>(
        &self,
        ctx: &'a DefaultVisitorContext<F, ()>,
        owner: &UncheckedType,
        member: &str,
    ) -> Option<&'a UncheckedType> {
        let owner_name = match owner {
            UncheckedType::Basic(ident) => ctx.ident(ident.id).0.to_string(),
            _ => return None,
        };
        let mut found = None;
        for index in 0..ctx.program().defs.len() {
            let (implementor, associated) = match ctx.program().abi_definition(DefId::from(index)) {
                DefinitionNode::Impl(node) => (&node.ty, &node.associated_types),
                DefinitionNode::TraitImpl(node) => (&node.ty, &node.associated_types),
                _ => continue,
            };
            let UncheckedType::Basic(ident) = implementor else {
                continue;
            };
            let implementor_name = ctx.ident(ident.id).0.as_str();
            if implementor_name != owner_name {
                continue;
            }
            let Some((_, value)) = associated.iter().find(|(name, _)| ctx.ident(name.id).0 == member) else {
                continue;
            };
            if found.replace(&value.ty).is_some() {
                return None;
            }
        }
        found
    }


    fn compute_struct_layouts<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        struct_nodes: &BTreeMap<String, &StructNode>,
    ) -> Result<HashMap<String, StructLayout>, psy_common::Error> {
        let mut layouts = HashMap::new();
        let names = struct_nodes.keys().cloned().collect::<Vec<_>>();
        for name in names {
            let _ = self.compute_struct_layout(
                ctx,
                &name,
                struct_nodes,
                &mut layouts,
                &mut HashSet::new(),
                &mut HashSet::new(),
            )?;
        }
        Ok(layouts)
    }

    fn compute_struct_layout<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        name: &str,
        struct_nodes: &BTreeMap<String, &StructNode>,
        layouts: &mut HashMap<String, StructLayout>,
        visiting_aliases: &mut HashSet<String>,
        visiting_structs: &mut HashSet<String>,
    ) -> Result<StructLayout, psy_common::Error> {
        if let Some(layout) = layouts.get(name) {
            return Ok(layout.clone());
        }

        let Some(struct_node) = struct_nodes.get(name).copied() else {
            return Ok(StructLayout {
                felt_size: 0,
                fields: vec![],
            });
        };

        if !visiting_structs.insert(name.to_string()) {
            return Err(psy_common::Error::Message(format!("recursive struct '{name}'")));
        }

        let mut offset = 0usize;
        let mut fields = Vec::new();
        for (_field_name, field) in &struct_node.fields {
            if self.type_is_map_bearing(ctx, &field.ty, struct_nodes, visiting_structs, visiting_aliases)? {
                let padding = (4 - (offset % 4)) % 4;
                offset = offset
                    .checked_add(padding)
                    .ok_or_else(|| psy_common::Error::Message(format!("struct '{name}' alignment offset overflow")))?;
            }
            let footprint = self.state_felt_size_for_type(
                ctx,
                &field.ty,
                struct_nodes,
                layouts,
                visiting_aliases,
                visiting_structs,
            )?;
            fields.push(StructFieldLayout { offset });
            offset = offset
                .checked_add(footprint)
                .ok_or_else(|| psy_common::Error::Message(format!("struct '{name}' felt size overflow")))?;
        }
        visiting_structs.remove(name);

        let layout = StructLayout { felt_size: offset, fields };
        layouts.insert(name.to_string(), layout.clone());
        Ok(layout)
    }

    /// Compute felt_size for a type and whether it's map-bearing (for alignment).
    ///
    /// A type is map-bearing if it is or contains a map; its state-layout
    /// footprint counts the map's `(capacity + 1) * 4` felts (sentinel +
    /// capacity leaves) instead of the 0 felts a map occupies as a value.
    fn canonical_felt_size_and_is_map<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        ty: &UncheckedType,
        struct_nodes: &BTreeMap<String, &StructNode>,
        struct_layouts: &HashMap<String, StructLayout>,
    ) -> Result<(usize, bool), psy_common::Error> {
        if let Some((_, _, capacity)) = self.extract_imt_map_info(ctx, ty) {
            return Ok((checked_map_felt_size(capacity)?, true));
        }
        let mut layouts = struct_layouts.clone();
        let mut visiting = HashSet::new();
        let mut visiting_aliases = HashSet::new();
        if self.type_is_map_bearing(ctx, ty, struct_nodes, &mut visiting, &mut visiting_aliases)? {
            let footprint = self.state_felt_size_for_type(
                ctx,
                ty,
                struct_nodes,
                &mut layouts,
                &mut visiting_aliases,
                &mut HashSet::new(),
            )?;
            return Ok((footprint, true));
        }
        let size = self.felt_size_for_type(
            ctx,
            ty,
            struct_nodes,
            &mut layouts,
            &mut visiting_aliases,
            &mut HashSet::new(),
        )?;
        Ok((size, false))
    }

    /// Whether a type is or contains a map (`Map`/`NamespacedMap`/
    /// `ContractHashMap`, their `Ref` variants, `StorageRef`/arrays of
    /// map-bearing items, or a struct/alias resolving to any of these).
    fn type_is_map_bearing<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        ty: &UncheckedType,
        struct_nodes: &BTreeMap<String, &StructNode>,
        visiting: &mut HashSet<String>,
        visiting_aliases: &mut HashSet<String>,
    ) -> Result<bool, psy_common::Error> {
        if self.extract_imt_map_info(ctx, ty).is_some() {
            return Ok(true);
        }
        match ty {
            UncheckedType::Generic(identifier, params, _) => {
                let type_name = ctx.ident(*identifier).0.as_str();
                match type_name {
                    "MapRef" | "NamespacedMapRef" => Ok(params.len() == 3),
                    "StorageRef" => {
                        if params.len() != 1 {
                            return Ok(false);
                        }
                        self.type_is_map_bearing(ctx, &params[0], struct_nodes, visiting, visiting_aliases)
                    }
                    "ArrayRef" => {
                        if params.len() != 2 {
                            return Ok(false);
                        }
                        self.type_is_map_bearing(ctx, &params[0], struct_nodes, visiting, visiting_aliases)
                    }
                    _ => {
                        for param in params {
                            if self.type_is_map_bearing(ctx, param, struct_nodes, visiting, visiting_aliases)? {
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    }
                }
            }
            UncheckedType::Array(inner, _, _) => self.type_is_map_bearing(ctx, inner, struct_nodes, visiting, visiting_aliases),
            UncheckedType::Tuple(elements, _) => {
                for element in elements {
                    if self.type_is_map_bearing(ctx, element, struct_nodes, visiting, visiting_aliases)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            UncheckedType::Path(path) => match self.resolved_path_type(ctx, path) {
                Some(resolved) => self.type_is_map_bearing(ctx, resolved, struct_nodes, visiting, visiting_aliases),
                None => Ok(false),
            },
            UncheckedType::Basic(identifier) => {
                let name = ctx.ident(*identifier).0.to_string();
                if let Some(target) = self.type_alias_target(ctx, &name) {
                    if !visiting_aliases.insert(name.clone()) {
                        return Err(psy_common::Error::Message(format!("cyclic type alias '{name}'")));
                    }
                    let bearing = self.type_is_map_bearing(ctx, target, struct_nodes, visiting, visiting_aliases);
                    visiting_aliases.remove(&name);
                    return bearing;
                }
                let Some(struct_node) = struct_nodes.get(&name) else {
                    return Ok(false);
                };
                if !visiting.insert(name.clone()) {
                    return Ok(false);
                }
                let mut bearing = false;
                for field in struct_node.fields.values() {
                    if self.type_is_map_bearing(ctx, &field.ty, struct_nodes, visiting, visiting_aliases)? {
                        bearing = true;
                        break;
                    }
                }
                visiting.remove(&name);
                Ok(bearing)
            }
            _ => Ok(false),
        }
    }

    /// State-layout footprint of a type: like `felt_size_for_type`, but maps
    /// (and map refs) occupy `(capacity + 1) * 4` felts instead of 0, so
    /// composites containing maps fold to their full storage footprint.
    fn state_felt_size_for_type<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        ty: &UncheckedType,
        struct_nodes: &BTreeMap<String, &StructNode>,
        layouts: &mut HashMap<String, StructLayout>,
        visiting_aliases: &mut HashSet<String>,
        visiting_structs: &mut HashSet<String>,
    ) -> Result<usize, psy_common::Error> {
        if let Some((_, _, capacity)) = self.extract_imt_map_info(ctx, ty) {
            return checked_map_felt_size(capacity);
        }
        match ty {
            UncheckedType::Generic(identifier, params, _) => {
                let type_name = ctx.ident(*identifier).0.as_str();
                match type_name {
                    "MapRef" | "NamespacedMapRef" if params.len() == 3 => {
                        let capacity = self.const_len_from_type(ctx, &params[2]).unwrap_or(0);
                        checked_map_felt_size(capacity)
                    }
                    "StorageRef" if params.len() == 1 => {
                        self.state_felt_size_for_type(ctx, &params[0], struct_nodes, layouts, visiting_aliases, visiting_structs)
                    }
                    "ArrayRef" if params.len() == 2 => {
                        let element = self.state_felt_size_for_type(ctx, &params[0], struct_nodes, layouts, visiting_aliases, visiting_structs)?;
                        let length = self.const_len_from_type(ctx, &params[1]).unwrap_or(0);
                        element
                            .checked_mul(length)
                            .ok_or_else(|| psy_common::Error::Message(format!("array felt size overflow for length {length}")))
                    }
                    _ => self.felt_size_for_type(ctx, ty, struct_nodes, layouts, visiting_aliases, visiting_structs),
                }
            }
            UncheckedType::Array(inner, size, _) => {
                let element = self.state_felt_size_for_type(ctx, inner, struct_nodes, layouts, visiting_aliases, visiting_structs)?;
                let length = usize::try_from(size.as_u64().unwrap_or(0))
                    .map_err(|_| psy_common::Error::Message("array length does not fit in usize".into()))?;
                element
                    .checked_mul(length)
                    .ok_or_else(|| psy_common::Error::Message(format!("array felt size overflow for length {length}")))
            }
            UncheckedType::Tuple(elements, _) => elements.iter().try_fold(0usize, |acc, element| {
                let part = self.state_felt_size_for_type(ctx, element, struct_nodes, layouts, visiting_aliases, visiting_structs)?;
                acc.checked_add(part)
                    .ok_or_else(|| psy_common::Error::Message("tuple felt size overflow".into()))
            }),
            UncheckedType::Path(path) => match self.resolved_path_type(ctx, path) {
                Some(resolved) => self.state_felt_size_for_type(ctx, resolved, struct_nodes, layouts, visiting_aliases, visiting_structs),
                None => Ok(0),
            },
            UncheckedType::Basic(identifier) => {
                let name = ctx.ident(*identifier).0.to_string();
                if let Some(target) = self.type_alias_target(ctx, &name) {
                    if !visiting_aliases.insert(name.clone()) {
                        return Err(psy_common::Error::Message(format!("cyclic type alias '{name}'")));
                    }
                    let size = self.state_felt_size_for_type(ctx, target, struct_nodes, layouts, visiting_aliases, visiting_structs);
                    visiting_aliases.remove(&name);
                    return size;
                }
                self.felt_size_for_named_type(&name, struct_nodes, layouts, ctx, visiting_aliases, visiting_structs)
            }
            _ => self.felt_size_for_type(ctx, ty, struct_nodes, layouts, visiting_aliases, visiting_structs),
        }
    }

    fn felt_size_for_named_type<F: Clone + From<u32> + Debug>(
        &self,
        type_name: &str,
        struct_nodes: &BTreeMap<String, &StructNode>,
        layouts: &mut HashMap<String, StructLayout>,
        ctx: &DefaultVisitorContext<F, ()>,
        visiting_aliases: &mut HashSet<String>,
        visiting_structs: &mut HashSet<String>,
    ) -> Result<usize, psy_common::Error> {
        if let Some(target) = self.type_alias_target(ctx, type_name) {
            if !visiting_aliases.insert(type_name.to_string()) {
                return Err(psy_common::Error::Message(format!("cyclic type alias '{type_name}'")));
            }
            let size = self.felt_size_for_type(ctx, target, struct_nodes, layouts, visiting_aliases, visiting_structs);
            visiting_aliases.remove(type_name);
            return size;
        }

        Ok(match type_name {
            "Felt" | "bool" | "Bool" | "i64" | "u32" => 1,
            "u64" => 2,
            "u128" => 4,
            "u256" => 8,
            "QHashOut" | "Hash" => 4,
            other if struct_nodes.contains_key(other) => {
                self.compute_struct_layout(ctx, other, struct_nodes, layouts, visiting_aliases, visiting_structs)?
                    .felt_size
            }
            _ => 0,
        })
    }

    fn felt_size_for_type<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        ty: &UncheckedType,
        struct_nodes: &BTreeMap<String, &StructNode>,
        layouts: &mut HashMap<String, StructLayout>,
        visiting_aliases: &mut HashSet<String>,
        visiting_structs: &mut HashSet<String>,
    ) -> Result<usize, psy_common::Error> {
        if self.extract_imt_map_info(ctx, ty).is_some() {
            return Ok(0);
        }

        match ty {
            UncheckedType::Basic(identifier) => {
                self.felt_size_for_named_type(ctx.ident(*identifier).0.as_str(), struct_nodes, layouts, ctx, visiting_aliases, visiting_structs)
            }
            UncheckedType::Path(path) => match self.resolved_path_type(ctx, path) {
                Some(resolved) => self.felt_size_for_type(ctx, resolved, struct_nodes, layouts, visiting_aliases, visiting_structs),
                None => Ok(0),
            },
            UncheckedType::Array(inner, size, _) => {
                let unit = self.felt_size_for_type(ctx, inner, struct_nodes, layouts, visiting_aliases, visiting_structs)?;
                let length = usize::try_from(size.as_u64().unwrap_or(0))
                    .map_err(|_| psy_common::Error::Message("array length does not fit in usize".into()))?;
                unit.checked_mul(length)
                    .ok_or_else(|| psy_common::Error::Message(format!("array felt size overflow for length {length}")))
            }
            UncheckedType::Tuple(elements, _) => elements.iter().try_fold(0usize, |acc, element| {
                let part = self.felt_size_for_type(ctx, element, struct_nodes, layouts, visiting_aliases, visiting_structs)?;
                acc.checked_add(part)
                    .ok_or_else(|| psy_common::Error::Message("tuple felt size overflow".into()))
            }),
            UncheckedType::Generic(identifier, _, _) => {
                self.felt_size_for_named_type(ctx.ident(*identifier).0.as_str(), struct_nodes, layouts, ctx, visiting_aliases, visiting_structs)
            }
            _ => Ok(0),
        }
    }

    fn extract_imt_map_info<F: Clone + From<u32> + Debug>(&self, ctx: &DefaultVisitorContext<F, ()>, ty: &UncheckedType) -> Option<(String, String, usize)> {
        let UncheckedType::Generic(identifier, generics, _) = ty else {
            return None;
        };
        let type_name = ctx.ident(*identifier).0.as_str();
        if type_name != "Map" && type_name != "NamespacedMap" && type_name != "ContractHashMap" {
            return None;
        }
        if generics.len() < 3 {
            return None;
        }
        let key_type = self.stringify_unchecked_type(ctx, &generics[0]);
        let value_type = self.stringify_unchecked_type(ctx, &generics[1]);
        let capacity = self.const_len_from_type(ctx, &generics[2])?;
        Some((key_type, value_type, capacity))
    }

    /// A concrete length: a literal, or a `const` whose value is a literal
    /// integer. A name whose value is not a literal is not a length.
    fn const_len_from_type<F: Clone + From<u32> + Debug>(&self, ctx: &DefaultVisitorContext<F, ()>, ty: &UncheckedType) -> Option<usize> {
        self.resolved_const_len(ctx, ty, &mut HashSet::new())
    }

    fn resolved_const_len<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        ty: &UncheckedType,
        seen: &mut HashSet<String>,
    ) -> Option<usize> {
        match ty {
            UncheckedType::Const(value, _) => value.as_u64().and_then(|value| usize::try_from(value).ok()),
            UncheckedType::Basic(identifier) => {
                let name = ctx.ident(*identifier).0.to_string();
                if !seen.insert(name.clone()) {
                    return None;
                }
                let value = self.find_const_in_scope(ctx, identifier.location, &name)?;
                self.const_expr_to_usize(ctx, value)
            }
            UncheckedType::Path(path) => {
                let target_ident = path.target.as_basic()?;
                let target_name = ctx.ident(target_ident.id).0.to_string();
                if !seen.insert(format!("{path:?}")) {
                    return None;
                }
                if let Some(root) = path.root.as_ref() {
                    let mut segments = Vec::with_capacity(1 + path.segments.len());
                    segments.push(root.as_basic()?.id);
                    for seg in &path.segments {
                        segments.push(seg.as_basic()?.id);
                    }
                    let enclosing = self.enclosing_module_for_location(ctx, path.location);
                    let mod_id = self.resolve_module_path(ctx, enclosing, &segments)?;
                    let value = self.find_const_in_module(ctx, mod_id, &target_name)?;
                    return self.const_expr_to_usize(ctx, value);
                }
                let value = self.find_const_in_scope(ctx, target_ident.location, &target_name)?;
                self.const_expr_to_usize(ctx, value)
            }
            _ => None,
        }
    }

    fn const_expr_to_usize<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        expr_id: psy_ast::ExprId,
    ) -> Option<usize> {
        let numeric = match ctx.expression(expr_id) {
            ExprNode::Value(ValueNode::Uint(limbs, _, _)) => Some(limbs[0] as u64 | (limbs[1] as u64) << 32),
            ExprNode::Value(ValueNode::Felt(felt, _)) => literal_u64(felt),
            ExprNode::Value(ValueNode::IntLiteral(n, _)) => Some(*n),
            _ => None,
        }?;
        usize::try_from(numeric).ok()
    }

    fn find_const_in_module<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        module_id: psy_ast::ModuleId,
        name: &str,
    ) -> Option<psy_ast::ExprId> {
        ctx.module(module_id).definitions.iter().find_map(|&def_id| {
            match ctx.program().abi_definition(def_id).as_const() {
                Some(item) if ctx.ident(item.name).0 == name => Some(item.value),
                _ => None,
            }
        })
    }

    fn crate_root_module<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        mut module_id: psy_ast::ModuleId,
    ) -> psy_ast::ModuleId {
        while let Some(parent) = ctx.program().modules[module_id].parent() {
            module_id = parent;
        }
        module_id
    }

    fn walk_module_segments<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        mut current: psy_ast::ModuleId,
        segments: &[psy_ast::IdentId],
    ) -> Option<psy_ast::ModuleId> {
        let modules = &ctx.program().modules;
        for &seg in segments {
            current = match seg {
                psy_ast::IdentId::SELF => current,
                psy_ast::IdentId::SUPER => modules[current].parent()?,
                _ => modules[current]
                    .children()
                    .iter()
                    .copied()
                    .find(|&child| modules[child].data().name.id == seg)?,
            };
        }
        Some(current)
    }

    fn resolve_module_path<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        enclosing: Option<psy_ast::ModuleId>,
        segments: &[psy_ast::IdentId],
    ) -> Option<psy_ast::ModuleId> {
        let (&first, rest) = segments.split_first()?;
        let modules = &ctx.program().modules;
        match first {
            psy_ast::IdentId::SELF => self.walk_module_segments(ctx, enclosing?, rest),
            psy_ast::IdentId::SUPER => self.walk_module_segments(ctx, modules[enclosing?].parent()?, rest),
            psy_ast::IdentId::CRATE => self.walk_module_segments(ctx, self.crate_root_module(ctx, enclosing?), rest),
            _ => {
                if let Some(scope) = enclosing {
                    if let Some(found) = self.walk_module_segments(ctx, scope, segments) {
                        return Some(found);
                    }
                    let root = self.crate_root_module(ctx, scope);
                    if let Some(found) = self.walk_module_segments(ctx, root, segments) {
                        return Some(found);
                    }
                }
                let mut matches = modules
                    .iter()
                    .filter(|node| node.parent().is_none() && node.data().name.id == first)
                    .filter_map(|node| self.walk_module_segments(ctx, node.id(), rest));
                let first_match = matches.next()?;
                if matches.next().is_some() {
                    return None;
                }
                Some(first_match)
            }
        }
    }

    fn enclosing_module_for_location<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        location: psy_ast::Location,
    ) -> Option<psy_ast::ModuleId> {
        let mut best_span: Option<(psy_ast::ModuleId, usize)> = None;
        let mut first_same_file: Option<psy_ast::ModuleId> = None;
        for node in ctx.program().modules.iter() {
            let data = node.data();
            if data.file_id != location.file_id {
                continue;
            }
            if first_same_file.is_none() {
                first_same_file = Some(node.id());
            }
            let mod_loc = data.location;
            if mod_loc.end > mod_loc.start && mod_loc.start <= location.start && location.end <= mod_loc.end {
                let span = mod_loc.end - mod_loc.start;
                if best_span.is_none_or(|(_, best)| span < best) {
                    best_span = Some((node.id(), span));
                }
            }
        }
        best_span.map(|(id, _)| id).or(first_same_file)
    }

    fn find_const_in_imports<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        enclosing: psy_ast::ModuleId,
        name: &str,
    ) -> Option<psy_ast::ExprId> {
        let mut found: Option<(psy_ast::ModuleId, psy_ast::ExprId)> = None;
        for &def_id in &ctx.module(enclosing).definitions {
            let Some(use_node) = ctx.program().abi_definition(def_id).as_use() else {
                continue;
            };
            if let Some(target) = &use_node.target {
                if ctx.ident(target.id).0 != name {
                    continue;
                }
            }
            let path_segments: Vec<_> = std::iter::once(use_node.kind.id)
                .chain(use_node.segments.iter().map(|seg| seg.id))
                .collect();
            let Some(mod_id) = self.resolve_module_path(ctx, Some(enclosing), &path_segments) else {
                continue;
            };
            let Some(expr) = self.find_const_in_module(ctx, mod_id, name) else {
                continue;
            };
            if let Some((prev_mod, _)) = found {
                if prev_mod != mod_id {
                    return None;
                }
            } else {
                found = Some((mod_id, expr));
            }
        }
        found.map(|(_, expr)| expr)
    }

    fn find_const_in_scope<F: Clone + From<u32> + Debug>(
        &self,
        ctx: &DefaultVisitorContext<F, ()>,
        location: psy_ast::Location,
        name: &str,
    ) -> Option<psy_ast::ExprId> {
        if let Some(enclosing) = self.enclosing_module_for_location(ctx, location) {
            if let Some(expr) = self.find_const_in_module(ctx, enclosing, name) {
                return Some(expr);
            }
            if let Some(expr) = self.find_const_in_imports(ctx, enclosing, name) {
                return Some(expr);
            }
            let mut parent = ctx.program().modules[enclosing].parent();
            while let Some(parent_id) = parent {
                if let Some(expr) = self.find_const_in_module(ctx, parent_id, name) {
                    return Some(expr);
                }
                parent = ctx.program().modules[parent_id].parent();
            }
            return None;
        }
        if !ctx.program().modules.is_empty() {
            return None;
        }
        let mut matches = (0..ctx.program().defs.len()).filter_map(|index| {
            let def_id = DefId::from(index);
            match ctx.program().abi_definition(def_id).as_const() {
                Some(item) if ctx.ident(item.name).0 == name => Some(item.value),
                _ => None,
            }
        });
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(first)
    }


    fn stringify_unchecked_type<F: Clone + From<u32> + Debug>(&self, ctx: &DefaultVisitorContext<F, ()>, ty: &UncheckedType) -> String {
        match ty {
            UncheckedType::Basic(identifier) => ctx.ident(*identifier).0.to_string(),
            UncheckedType::Const(value, _) => match value {
                psy_ast::ConstValue::Felt(value) => value.to_string(),
                psy_ast::ConstValue::U32(value) => format!("{value}u32"),
                psy_ast::ConstValue::Bool(value) => value.to_string(),
            },
            UncheckedType::Generic(identifier, generics, _) => {
                let inner = generics
                    .iter()
                    .map(|generic| self.stringify_unchecked_type(ctx, generic))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}<{}>", ctx.ident(*identifier).0, inner)
            }
            UncheckedType::Array(inner, size, _) => format!("[{}; {}]", self.stringify_unchecked_type(ctx, inner), size),
            UncheckedType::Tuple(items, _) => {
                let inner = items
                    .iter()
                    .map(|item| self.stringify_unchecked_type(ctx, item))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("({inner})")
            }
            UncheckedType::Path(path) => match self.resolved_path_type(ctx, path) {
                Some(resolved) => self.stringify_unchecked_type(ctx, resolved),
                None => "unresolved".to_string(),
            },
            UncheckedType::TraitCast(inner, trait_ty, _) => format!(
                "{} as {}",
                self.stringify_unchecked_type(ctx, inner),
                self.stringify_unchecked_type(ctx, trait_ty)
            ),
            UncheckedType::FunctionSignature(_, _) => "fn".to_string(),
            UncheckedType::Unknown => "unknown".to_string(),
        }
    }
}

fn literal_u64<F: Clone + From<u32> + Debug>(felt: &F) -> Option<u64> {
    // `u32` prints as its value. A real felt prints a bare integer for `Felt`
    // and `<n>u32` for `u32`; anything else is not a literal capacity.
    let raw = format!("{felt:?}");
    let digits = raw.strip_suffix("u32").unwrap_or(raw.as_str());
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// `ceil(log2(value))` for `value >= 1`; returns 0 for `value <= 1`.
fn ceil_log2(value: u64) -> u16 {
    if value <= 1 {
        return 0;
    }
    (u64::BITS - (value - 1).leading_zeros()) as u16
}

fn checked_map_felt_size(capacity: usize) -> Result<usize, psy_common::Error> {
    capacity
        .checked_add(1)
        .and_then(|leaves| leaves.checked_mul(4))
        .ok_or_else(|| psy_common::Error::Message(format!("map felt size overflow for capacity {capacity}")))
}

fn state_tree_height_for_total_felts(total_felts: usize) -> u16 {
    let total_leaves = total_felts.max(1).saturating_add(3) / 4;
    ceil_log2(total_leaves as u64).max(4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use psy_ast::{AttrNode, ConstValue, DefinitionNode, Identifier, Location, PathNode, StructField, StructNode, Visibility};

    fn type_fixture() -> (Program<u32>, HashMap<&'static str, Identifier>) {
        let mut program = Program::new();
        let identifiers = ["Felt", "Bool", "u32", "u64", "u128", "u256", "Hash", "Widget", "Map", "NamespacedMap", "Other"]
            .into_iter()
            .map(|name| {
                let id = program.interner.intern_ident(name);
                (name, Identifier::new(id, Location::default()))
            })
            .collect();
        (program, identifiers)
    }

    #[test]
    fn state_tree_height_accounts_for_four_felts_per_leaf() {
        assert_eq!(state_tree_height_for_total_felts(0), 4);
        assert_eq!(state_tree_height_for_total_felts(64), 4);
        assert_eq!(state_tree_height_for_total_felts(65), 5);
        assert_eq!(state_tree_height_for_total_felts(128), 5);
        assert_eq!(state_tree_height_for_total_felts(129), 6);
    }
    #[test]
    fn map_layout_reserves_sentinel_and_capacity_before_next_field() {
        let (mut program, identifiers) = type_fixture();
        let mut ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let extractor = AbiExtractor::new("Contract".into());
        let map = UncheckedType::Generic(
            identifiers["Map"],
            vec![
                UncheckedType::Basic(identifiers["Felt"]),
                UncheckedType::Basic(identifiers["Felt"]),
                UncheckedType::Const(ConstValue::U32(4), Location::default()),
            ],
            Location::default(),
        );
        let next = UncheckedType::Basic(identifiers["Felt"]);
        let balances_name = Identifier::new(ctx.intern("balances"), Location::default());
        let tail_name = Identifier::new(ctx.intern("tail"), Location::default());
        let field = |name, ty| {
            (
                name,
                StructField {
                    ty,
                    attrs: Vec::new(),
                    visibility: Visibility::Public,
                    comments: Vec::new(),
                    location: Location::default(),
                },
            )
        };
        let contract = StructNode {
            name: identifiers["Widget"],
            generic_parameters: Vec::new(),
            fields: [field(balances_name, map), field(tail_name, next)].into_iter().collect(),
            attrs: Vec::new(),
            visibility: Visibility::Public,
            comments: Vec::new(),
            location: Location::default(),
            is_generated: false,
        };

        let (state, manifest, total) = extractor
            .extract_canonical_state(&ctx, &contract, &BTreeMap::new(), &HashMap::new())
            .unwrap();

        assert_eq!(state[0].offset, 0);
        assert!(matches!(state[0].ty, TypeRef::Map { capacity: 4, .. }));
        assert_eq!(state[0].felt_size, 20);
        assert_eq!(state[1].offset, 20);
        assert_eq!(state[1].felt_size, 1);
        assert_eq!(manifest.len(), state.len());
        assert_eq!(total, 21);
    }



    #[test]
    fn map_bearing_fields_are_aligned_in_canonical_state_and_struct_layout() {
        let (mut program, identifiers) = type_fixture();
        let mut ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let extractor = AbiExtractor::new("Contract".into());
        let map = UncheckedType::Generic(
            identifiers["Map"],
            vec![
                UncheckedType::Basic(identifiers["Felt"]),
                UncheckedType::Basic(identifiers["Felt"]),
                UncheckedType::Const(ConstValue::U32(4), Location::default()),
            ],
            Location::default(),
        );
        let felt = UncheckedType::Basic(identifiers["Felt"]);
        let prefix_name = Identifier::new(ctx.intern("prefix"), Location::default());
        let balances_name = Identifier::new(ctx.intern("balances"), Location::default());
        let tail_name = Identifier::new(ctx.intern("tail"), Location::default());
        let field = |name, ty| {
            (
                name,
                StructField {
                    ty,
                    attrs: Vec::new(),
                    visibility: Visibility::Public,
                    comments: Vec::new(),
                    location: Location::default(),
                },
            )
        };
        let contract = StructNode {
            name: identifiers["Widget"],
            generic_parameters: Vec::new(),
            fields: [field(prefix_name, felt.clone()), field(balances_name, map), field(tail_name, felt)]
                .into_iter()
                .collect(),
            attrs: Vec::new(),
            visibility: Visibility::Public,
            comments: Vec::new(),
            location: Location::default(),
            is_generated: false,
        };

        let (state, manifest, total) = extractor
            .extract_canonical_state(&ctx, &contract, &BTreeMap::new(), &HashMap::new())
            .unwrap();

        assert_eq!(state[0].offset, 0);
        assert_eq!(state[0].felt_size, 1);
        assert_eq!(state[1].offset, 4, "map-bearing field aligned to a multiple of 4");
        assert_eq!(state[1].felt_size, 20);
        assert_eq!(state[2].offset, 24);
        assert_eq!(state[2].felt_size, 1);
        assert_eq!(manifest, state);
        assert_eq!(total, 25);

        let struct_nodes = BTreeMap::from([("Widget".to_string(), &contract)]);
        let layout = extractor
            .compute_struct_layout(&ctx, "Widget", &struct_nodes, &mut HashMap::new(), &mut HashSet::new(), &mut HashSet::new())
            .unwrap();
        assert_eq!(layout.felt_size, 25);
        assert_eq!(layout.fields[0].offset, 0);
        assert_eq!(layout.fields[1].offset, 4);
        assert_eq!(layout.fields[2].offset, 24);
    }

    #[test]
    fn capacity_128_map_inside_struct_yields_tree_height_8() {
        let mut program = Program::<u32>::new();
        let felt_id = program.interner.intern_ident("Felt");
        let map_id = program.interner.intern_ident("Map");
        let inner_id = program.interner.intern_ident("Inner");
        let wrapped_id = program.interner.intern_ident("Wrapped");
        let contract_attr_id = program.interner.intern_ident("contract");
        let balances_id = program.interner.intern_ident("balances");
        let holder_id = program.interner.intern_ident("holder");
        let tail_id = program.interner.intern_ident("tail");
        let ident = |id| Identifier::new(id, Location::default());
        let field = |name_id, ty| {
            (
                Identifier::new(name_id, Location::default()),
                StructField {
                    ty,
                    attrs: Vec::new(),
                    visibility: Visibility::Public,
                    comments: Vec::new(),
                    location: Location::default(),
                },
            )
        };
        let map128 = UncheckedType::Generic(
            ident(map_id),
            vec![
                UncheckedType::Basic(ident(felt_id)),
                UncheckedType::Basic(ident(felt_id)),
                UncheckedType::Const(ConstValue::U32(128), Location::default()),
            ],
            Location::default(),
        );
        let inner = StructNode {
            name: ident(inner_id),
            generic_parameters: Vec::new(),
            fields: [field(balances_id, map128)].into_iter().collect(),
            attrs: Vec::new(),
            visibility: Visibility::Public,
            comments: Vec::new(),
            location: Location::default(),
            is_generated: false,
        };
        let contract = StructNode {
            name: ident(wrapped_id),
            generic_parameters: Vec::new(),
            fields: [
                field(holder_id, UncheckedType::Basic(ident(inner_id))),
                field(tail_id, UncheckedType::Basic(ident(felt_id))),
            ]
            .into_iter()
            .collect(),
            attrs: vec![AttrNode {
                path: Vec::new(),
                name: ident(contract_attr_id),
                properties: Vec::new(),
                location: Location::default(),
            }],
            visibility: Visibility::Public,
            comments: Vec::new(),
            location: Location::default(),
            is_generated: false,
        };
        program.defs.alloc_item(DefinitionNode::Struct(inner));
        program.defs.alloc_item(DefinitionNode::Struct(contract));

        let extractor = AbiExtractor::new("Wrapped".into());
        assert_eq!(extractor.compute_state_tree_height(&mut program).unwrap(), 8);
    }

    #[test]
    fn ceil_log2_handles_zero_one_powers_and_u64_boundaries() {
        assert_eq!(ceil_log2(0), 0);
        assert_eq!(ceil_log2(1), 0);
        assert_eq!(ceil_log2(2), 1);
        assert_eq!(ceil_log2(3), 2);
        assert_eq!(ceil_log2(4), 2);
        assert_eq!(ceil_log2(5), 3);
        assert_eq!(ceil_log2(1u64 << 63), 63);
        assert_eq!(ceil_log2(u64::MAX), 64);
    }

    #[test]
    fn state_tree_height_saturates_large_felt_counts_without_overflow() {
        let height = state_tree_height_for_total_felts(usize::MAX);

        assert!(height >= 4);
        assert!(height <= u16::MAX);
    }

    #[test]
    fn state_tree_height_clamps_small_layouts_to_the_minimum_tree() {
        // 1..=16 felts all pack into at most 4 leaves (2^2), clamped to min 4.
        for felts in 1..=16 {
            assert_eq!(state_tree_height_for_total_felts(felts), 4, "felts = {felts}");
        }
        // 17 felts round up to 5 leaves, which needs height 3 — still clamped.
        assert_eq!(state_tree_height_for_total_felts(17), 4);
        // The clamp stops binding once 256 leaves (2^8) are exceeded: 1024 felts
        // are exactly 256 leaves (height 8), 1025 spill into 257 (height 9).
        assert_eq!(state_tree_height_for_total_felts(1024), 8);
        assert_eq!(state_tree_height_for_total_felts(1025), 9);
    }

    #[test]
    fn state_tree_height_saturates_instead_of_panicking_at_usize_max_neighbors() {
        // saturating_add(3) on usize::MAX must not wrap around to a small value.
        assert_eq!(state_tree_height_for_total_felts(usize::MAX), state_tree_height_for_total_felts(usize::MAX - 3));
        assert_eq!(state_tree_height_for_total_felts(usize::MAX - 2), state_tree_height_for_total_felts(usize::MAX));
    }

    #[test]
    fn test_abi_extractor_creation() {
        let extractor = AbiExtractor::new("TestContract".to_string());
        assert_eq!(extractor.contract_name, "TestContract");
    }

    #[test]
    fn test_internal_type_filtering() {
        let extractor = AbiExtractor::new("TestContract".to_string());
        let mk_struct = |is_generated| StructNode {
            name: Identifier::new(psy_ast::IdentId::from(0), psy_ast::Location::default()),
            fields: Default::default(),
            generic_parameters: vec![],
            attrs: vec![],
            visibility: Visibility::Public,
            comments: vec![],
            location: psy_ast::Location::default(),
            is_generated,
        };
        let user_struct = mk_struct(false);
        let generated_struct = mk_struct(true);

        assert!(extractor.is_internal_type("ContractMetadata", &user_struct));
        assert!(extractor.is_internal_type("StorageRef", &user_struct));
        assert!(extractor.is_internal_type("ArrayRef", &user_struct));
        assert!(extractor.is_internal_type("MapRef", &user_struct));
        assert!(extractor.is_internal_type("NamespacedMapRef", &user_struct));
        assert!(extractor.is_internal_type("ContractRef", &generated_struct));
        assert!(extractor.is_internal_type("SomeStructRef", &generated_struct));

        assert!(!extractor.is_internal_type("AssetRef", &user_struct));
        assert!(!extractor.is_internal_type("Contract", &user_struct));
        assert!(!extractor.is_internal_type("UserInfo", &user_struct));
        assert!(!extractor.is_internal_type("Balance", &user_struct));
    }

    #[test]
    fn tuple_type_emits_tuple_typeref_instead_of_felt_fallback() {
        let (mut program, identifiers) = type_fixture();
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let extractor = AbiExtractor::new("Contract".into());
        let tuple_ty = UncheckedType::Tuple(
            vec![
                UncheckedType::Basic(identifiers["u32"]),
                UncheckedType::Basic(identifiers["Hash"]),
            ],
            psy_ast::Location::default(),
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &tuple_ty, &mut HashSet::new()).unwrap(),
            TypeRef::Tuple {
                elements: vec![
                    TypeRef::Primitive { name: PrimitiveTypeName::U32 },
                    TypeRef::Primitive { name: PrimitiveTypeName::Hash },
                ],
            }
        );
    }

    #[test]
    fn cross_module_map_capacity_prefers_enclosing_module_const() {
        use psy_ast::{ConstNode, ExprNode, Location, ModuleNode, ValueNode};
        use psy_common::FileId;

        let mut program = Program::<u32>::new();
        let cap_ident = program.interner.intern_ident("CAP");
        let mod_a_name = program.interner.intern_ident("mod_a");
        let mod_b_name = program.interner.intern_ident("mod_b");
        let u32_ident = program.interner.intern_ident("u32");
        let map_ident = program.interner.intern_ident("Map");
        let hash_ident = program.interner.intern_ident("Hash");
        let felt_ident = program.interner.intern_ident("Felt");

        let expr_4 = program.exprs.alloc_item(ExprNode::Value(ValueNode::IntLiteral(4, Location::new(FileId(1), 0, 1))));
        let expr_16 = program.exprs.alloc_item(ExprNode::Value(ValueNode::IntLiteral(16, Location::new(FileId(2), 0, 2))));

        let const_a = program.defs.alloc_item(DefinitionNode::Const(ConstNode {
            name: Identifier::new(cap_ident, Location::new(FileId(1), 0, 3)),
            ty: UncheckedType::Basic(Identifier::new(u32_ident, Location::new(FileId(1), 0, 3))),
            value: expr_4,
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(1), 0, 10),
        }));
        let const_b = program.defs.alloc_item(DefinitionNode::Const(ConstNode {
            name: Identifier::new(cap_ident, Location::new(FileId(2), 0, 3)),
            ty: UncheckedType::Basic(Identifier::new(u32_ident, Location::new(FileId(2), 0, 3))),
            value: expr_16,
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(2), 0, 10),
        }));

        program.modules.add_node(ModuleNode {
            name: Identifier::new(mod_a_name, Location::new(FileId(1), 0, 50)),
            file_id: FileId(1),
            modules: vec![],
            inline_modules: vec![],
            definitions: vec![const_a],
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(1), 0, 50),
        });
        program.modules.add_node(ModuleNode {
            name: Identifier::new(mod_b_name, Location::new(FileId(2), 0, 50)),
            file_id: FileId(2),
            modules: vec![],
            inline_modules: vec![],
            definitions: vec![const_b],
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(2), 0, 50),
        });

        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let extractor = AbiExtractor::new("Contract".into());
        let map_in_b = UncheckedType::Generic(
            Identifier::new(map_ident, Location::new(FileId(2), 20, 40)),
            vec![
                UncheckedType::Basic(Identifier::new(hash_ident, Location::new(FileId(2), 24, 28))),
                UncheckedType::Basic(Identifier::new(felt_ident, Location::new(FileId(2), 30, 34))),
                UncheckedType::Basic(Identifier::new(cap_ident, Location::new(FileId(2), 36, 39))),
            ],
            Location::new(FileId(2), 20, 40),
        );
        assert!(matches!(
            extractor.unchecked_type_to_typeref(&ctx, &map_in_b, &mut HashSet::new()).unwrap(),
            TypeRef::Map { capacity: 16, .. }
        ));
    }

    #[test]
    fn qualified_and_imported_map_capacity_resolves_full_module_path_and_rejects_ambiguity() {
        use psy_ast::{ConstNode, ExprNode, Location, ModuleNode, UseNode, ValueNode};
        use psy_common::FileId;

        for reverse_order in [false, true] {
            let mut program = Program::<u32>::new();
            let root_id = program.interner.intern_ident("main");
            let mod_a = program.interner.intern_ident("a");
            let mod_b = program.interner.intern_ident("b");
            let limits = program.interner.intern_ident("limits");
            let consumer = program.interner.intern_ident("consumer");
            let cap = program.interner.intern_ident("CAP");
            let u32_ident = program.interner.intern_ident("u32");
            let map_ident = program.interner.intern_ident("Map");
            let hash_ident = program.interner.intern_ident("Hash");
            let felt_ident = program.interner.intern_ident("Felt");
            let crate_ident = program.interner.intern_ident("crate");

            let expr_a = program.exprs.alloc_item(ExprNode::Value(ValueNode::IntLiteral(4, Location::new(FileId(1), 0, 1))));
            let expr_b = program.exprs.alloc_item(ExprNode::Value(ValueNode::IntLiteral(32, Location::new(FileId(2), 0, 2))));
            let const_a = program.defs.alloc_item(DefinitionNode::Const(ConstNode {
                name: Identifier::new(cap, Location::new(FileId(1), 0, 3)),
                ty: UncheckedType::Basic(Identifier::new(u32_ident, Location::new(FileId(1), 0, 3))),
                value: expr_a,
                visibility: Visibility::Public,
                comments: vec![],
                location: Location::new(FileId(1), 0, 10),
            }));
            let const_b = program.defs.alloc_item(DefinitionNode::Const(ConstNode {
                name: Identifier::new(cap, Location::new(FileId(2), 0, 3)),
                ty: UncheckedType::Basic(Identifier::new(u32_ident, Location::new(FileId(2), 0, 3))),
                value: expr_b,
                visibility: Visibility::Public,
                comments: vec![],
                location: Location::new(FileId(2), 0, 10),
            }));
            let use_b_cap = program.defs.alloc_item(DefinitionNode::Use(UseNode {
                visibility: Visibility::Private,
                kind: Identifier::new(crate_ident, Location::new(FileId(3), 0, 5)),
                segments: vec![
                    Identifier::new(mod_b, Location::new(FileId(3), 7, 8)),
                    Identifier::new(limits, Location::new(FileId(3), 10, 16)),
                ],
                target: Some(Identifier::new(cap, Location::new(FileId(3), 18, 21))),
                comments: vec![],
                location: Location::new(FileId(3), 0, 22),
            }));

            let mk_mod = |name, file_id, defs| ModuleNode {
                name: Identifier::new(name, Location::new(FileId(file_id), 0, 60)),
                file_id: FileId(file_id),
                modules: vec![],
                inline_modules: vec![],
                definitions: defs,
                visibility: Visibility::Public,
                comments: vec![],
                location: Location::new(FileId(file_id), 0, 60),
            };
            let crate_root = program.modules.add_node(mk_mod(root_id, 0, vec![]));
            let (first_ns, first_const, second_ns, second_const) = if reverse_order {
                ((mod_b, 2), const_b, (mod_a, 1), const_a)
            } else {
                ((mod_a, 1), const_a, (mod_b, 2), const_b)
            };
            let ns1 = program.modules.add_node(mk_mod(first_ns.0, first_ns.1, vec![]));
            let lim1 = program.modules.add_node(mk_mod(limits, first_ns.1, vec![first_const]));
            program.modules.add_child(crate_root, ns1);
            program.modules.add_child(ns1, lim1);

            let ns2 = program.modules.add_node(mk_mod(second_ns.0, second_ns.1, vec![]));
            let lim2 = program.modules.add_node(mk_mod(limits, second_ns.1, vec![second_const]));
            program.modules.add_child(crate_root, ns2);
            program.modules.add_child(ns2, lim2);

            let consumer_mod = program.modules.add_node(mk_mod(consumer, 3, vec![use_b_cap]));
            program.modules.add_child(crate_root, consumer_mod);

            let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
            let extractor = AbiExtractor::new("Contract".into());
            let loc3 = Location::new(FileId(3), 30, 50);

            let imported_map = UncheckedType::Generic(
                Identifier::new(map_ident, loc3),
                vec![
                    UncheckedType::Basic(Identifier::new(hash_ident, loc3)),
                    UncheckedType::Basic(Identifier::new(felt_ident, loc3)),
                    UncheckedType::Basic(Identifier::new(cap, loc3)),
                ],
                loc3,
            );
            assert!(matches!(
                extractor.unchecked_type_to_typeref(&ctx, &imported_map, &mut HashSet::new()).unwrap(),
                TypeRef::Map { capacity: 32, .. }
            ));

            let qualified_a = UncheckedType::Path(Box::new(PathNode {
                root: Some(UncheckedType::Basic(Identifier::new(mod_a, loc3))),
                segments: vec![UncheckedType::Basic(Identifier::new(limits, loc3))],
                target: UncheckedType::Basic(Identifier::new(cap, loc3)),
                is_ty: true,
                location: loc3,
            }));
            let qualified_map = UncheckedType::Generic(
                Identifier::new(map_ident, loc3),
                vec![
                    UncheckedType::Basic(Identifier::new(hash_ident, loc3)),
                    UncheckedType::Basic(Identifier::new(felt_ident, loc3)),
                    qualified_a,
                ],
                loc3,
            );
            assert!(matches!(
                extractor.unchecked_type_to_typeref(&ctx, &qualified_map, &mut HashSet::new()).unwrap(),
                TypeRef::Map { capacity: 4, .. }
            ));

            let leaf_only = UncheckedType::Path(Box::new(PathNode {
                root: Some(UncheckedType::Basic(Identifier::new(limits, loc3))),
                segments: vec![],
                target: UncheckedType::Basic(Identifier::new(cap, loc3)),
                is_ty: true,
                location: loc3,
            }));
            let ambiguous_map = UncheckedType::Generic(
                Identifier::new(map_ident, loc3),
                vec![
                    UncheckedType::Basic(Identifier::new(hash_ident, loc3)),
                    UncheckedType::Basic(Identifier::new(felt_ident, loc3)),
                    leaf_only,
                ],
                loc3,
            );
            assert!(extractor.unchecked_type_to_typeref(&ctx, &ambiguous_map, &mut HashSet::new()).is_err());
        }
    }

    #[test]
    fn test_internal_function_filtering() {
        let extractor = AbiExtractor::new("TestContract".to_string());

        // Test internal functions
        assert!(extractor.is_internal_function("new"));
        assert!(extractor.is_internal_function("get"));
        assert!(extractor.is_internal_function("set"));

        // Test valid functions
        assert!(!extractor.is_internal_function("transfer"));
        assert!(!extractor.is_internal_function("mint"));
        assert!(!extractor.is_internal_function("claim"));
    }

    #[test]
    fn type_refs_cover_primitives_structs_arrays_paths_and_maps() {
        let (mut program, identifiers) = type_fixture();
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let extractor = AbiExtractor::new("Contract".into());
        let basic = |name| UncheckedType::Basic(identifiers[name]);

        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &basic("Felt"), &mut HashSet::new()).unwrap(),
            TypeRef::Primitive { name: PrimitiveTypeName::Felt }
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &basic("Bool"), &mut HashSet::new()).unwrap(),
            TypeRef::Primitive { name: PrimitiveTypeName::Bool }
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &basic("u32"), &mut HashSet::new()).unwrap(),
            TypeRef::Primitive { name: PrimitiveTypeName::U32 }
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &basic("u64"), &mut HashSet::new()).unwrap(),
            TypeRef::Primitive { name: PrimitiveTypeName::U64 }
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &basic("u128"), &mut HashSet::new()).unwrap(),
            TypeRef::Primitive { name: PrimitiveTypeName::U128 }
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &basic("u256"), &mut HashSet::new()).unwrap(),
            TypeRef::Primitive { name: PrimitiveTypeName::U256 }
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &basic("Hash"), &mut HashSet::new()).unwrap(),
            TypeRef::Primitive { name: PrimitiveTypeName::Hash }
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &basic("Widget"), &mut HashSet::new()).unwrap(),
            TypeRef::Struct { name: "Widget".into() }
        );

        let array = UncheckedType::Array(
            Box::new(basic("Hash")),
            ConstValue::U32(3),
            Location::default(),
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &array, &mut HashSet::new()).unwrap(),
            TypeRef::Array {
                item: Box::new(TypeRef::Primitive { name: PrimitiveTypeName::Hash }),
                length: 3,
                item_felt_size: 4,
            }
        );

        let path = UncheckedType::Path(Box::new(PathNode::from_target_ty(basic("u32"))));
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &path, &mut HashSet::new()).unwrap(),
            TypeRef::Primitive { name: PrimitiveTypeName::U32 }
        );

        let map = UncheckedType::Generic(
            identifiers["Map"],
            vec![basic("Hash"), basic("Widget"), UncheckedType::Const(ConstValue::Felt(16), Location::default())],
            Location::default(),
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &map, &mut HashSet::new()).unwrap(),
            TypeRef::Map {
                map_kind: MapKind::Map,
                key: Box::new(TypeRef::Primitive { name: PrimitiveTypeName::Hash }),
                value: Box::new(TypeRef::Struct { name: "Widget".into() }),
                capacity: 16,
                value_felt_size: 0,
                alignment_felts: 4,
            }
        );
    }

    /// The wire-size table is the ABI's storage-layout contract: one felt per
    /// 32 bits, with u32 staying exactly one felt.
    #[test]
    fn uint_felt_sizes_scale_with_width() {
        let (mut program, _identifiers) = type_fixture();
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let extractor = AbiExtractor::new("Contract".into());
        let no_structs = std::collections::BTreeMap::new();
        let mut layouts = std::collections::HashMap::new();
        for (name, size) in [("u32", 1usize), ("u64", 2), ("u128", 4), ("u256", 8)] {
            assert_eq!(
                extractor
                    .felt_size_for_named_type(name, &no_structs, &mut layouts, &ctx, &mut HashSet::new(), &mut HashSet::new())
                    .unwrap(),
                size,
                "{name} must occupy {size} felts"
            );
        }
    }

    #[test]
    fn map_and_type_string_helpers_cover_invalid_and_nested_shapes() {
        let (mut program, identifiers) = type_fixture();
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let extractor = AbiExtractor::new("Contract".into());
        let basic = |name| UncheckedType::Basic(identifiers[name]);
        let constant = |value| UncheckedType::Const(value, Location::default());

        assert_eq!(extractor.const_len_from_type(&ctx, &constant(ConstValue::Felt(9))), Some(9));
        assert_eq!(extractor.const_len_from_type(&ctx, &constant(ConstValue::U32(7))), Some(7));
        assert_eq!(extractor.const_len_from_type(&ctx, &constant(ConstValue::Bool(true))), None);
        assert_eq!(extractor.const_len_from_type(&ctx, &UncheckedType::Unknown), None);

        assert!(extractor
            .extract_canonical_map_info(&ctx, "Other", &[], &mut HashSet::new())
            .unwrap()
            .is_none());
        assert!(extractor
            .extract_canonical_map_info(&ctx, "Map", &[basic("Felt")], &mut HashSet::new())
            .unwrap()
            .is_none());
        assert!(extractor
            .extract_canonical_map_info(
                &ctx,
                "NamespacedMap",
                &[basic("Felt"), basic("u32"), constant(ConstValue::Bool(false))],
                &mut HashSet::new(),
            )
            .is_err());

        let tuple = UncheckedType::Tuple(vec![basic("Felt"), basic("u32")], Location::default());
        let nested = UncheckedType::Generic(
            identifiers["Other"],
            vec![tuple.clone(), constant(ConstValue::U32(2))],
            Location::default(),
        );
        assert_eq!(extractor.stringify_unchecked_type(&ctx, &tuple), "(Felt, u32)");
        assert_eq!(extractor.stringify_unchecked_type(&ctx, &nested), "Other<(Felt, u32), 2u32>");
        assert_eq!(
            extractor.stringify_unchecked_type(
                &ctx,
                &UncheckedType::TraitCast(
                    Box::new(basic("Widget")),
                    Box::new(basic("Other")),
                    Location::default(),
                ),
            ),
            "Widget as Other"
        );
        assert_eq!(extractor.stringify_unchecked_type(&ctx, &UncheckedType::Unknown), "unknown");
    }

    #[test]
    fn empty_program_has_minimum_tree_height_and_fallback_contract_name() {
        let mut program = Program::<u32>::new();
        let extractor = AbiExtractor::new("Fallback".into());
        assert_eq!(extractor.compute_state_tree_height(&mut program).unwrap(), 4);
        let abi = extractor.extract_abi(&mut program, 4, &HashMap::new()).unwrap();
        assert_eq!(abi.contract.name, "Fallback");
        assert!(abi.contract.state.is_empty());
        assert!(abi.contract.methods.is_empty());
        assert!(abi.types.is_empty());
    }

    fn program_with_contract(program: &mut Program<u32>, fields: Vec<(Identifier, StructField)>, extras: Vec<DefinitionNode>) -> Abi {
        let contract_name = Identifier::new(program.interner.intern_ident("Holder"), Location::default());
        let contract_attr = Identifier::new(program.interner.intern_ident("contract"), Location::default());
        for extra in extras {
            program.defs.alloc_item(extra);
        }
        program.defs.alloc_item(DefinitionNode::Struct(StructNode {
            name: contract_name,
            generic_parameters: Vec::new(),
            fields: fields.into_iter().collect(),
            attrs: vec![AttrNode {
                path: Vec::new(),
                name: contract_attr,
                properties: Vec::new(),
                location: Location::default(),
            }],
            visibility: Visibility::Public,
            comments: Vec::new(),
            location: Location::default(),
            is_generated: false,
        }));
        let extractor = AbiExtractor::new("Holder".into());
        let height = extractor.compute_state_tree_height(program).expect("compute state tree height");
        extractor.extract_abi(program, height, &HashMap::new()).expect("extract abi")
    }

    fn named_field(program: &mut Program<u32>, name: &str, ty: UncheckedType, visibility: Visibility) -> (Identifier, StructField) {
        (
            Identifier::new(program.interner.intern_ident(name), Location::default()),
            StructField {
                ty,
                attrs: Vec::new(),
                visibility,
                comments: Vec::new(),
                location: Location::default(),
            },
        )
    }

    fn felt_ty(program: &mut Program<u32>) -> UncheckedType {
        UncheckedType::Basic(Identifier::new(program.interner.intern_ident("Felt"), Location::default()))
    }

    fn map_ty(program: &mut Program<u32>, capacity: u32) -> UncheckedType {
        let felt = Identifier::new(program.interner.intern_ident("Felt"), Location::default());
        let map = Identifier::new(program.interner.intern_ident("Map"), Location::default());
        UncheckedType::Generic(
            map,
            vec![
                UncheckedType::Basic(felt),
                UncheckedType::Basic(felt),
                UncheckedType::Const(ConstValue::U32(capacity), Location::default()),
            ],
            Location::default(),
        )
    }

    #[test]
    fn private_prefix_public_scalar_manifest_keeps_the_private_range() {
        let mut program = Program::<u32>::new();
        let felt = felt_ty(&mut program);
        let hidden = named_field(&mut program, "hidden", felt.clone(), Visibility::Private);
        let shown = named_field(&mut program, "shown", felt, Visibility::Public);
        let abi = program_with_contract(&mut program, vec![hidden, shown], Vec::new());

        assert_eq!(abi.contract.state.len(), 1);
        assert_eq!(abi.contract.state[0].name, "shown");
        assert_eq!((abi.contract.state[0].offset, abi.contract.state[0].felt_size), (1, 1));

        let manifest = &abi.contract.state_layout;
        assert_eq!(manifest.field_count, 2);
        assert_eq!(manifest.slot_count, 2);
        assert_eq!(manifest.fields[0].name, "hidden");
        assert_eq!(manifest.fields[0].start_slot, 0);
        assert_eq!(manifest.fields[0].slot_count, 1);
        assert_eq!(manifest.fields[1].name, "shown");
        assert_eq!(manifest.fields[1].start_slot, 1);
        assert_eq!(manifest.fields[1].slot_count, 1);
    }

    #[test]
    fn trailing_private_and_all_private_storage_stay_in_the_manifest() {
        let mut program = Program::<u32>::new();
        let felt = felt_ty(&mut program);
        let shown = named_field(&mut program, "shown", felt.clone(), Visibility::Public);
        let tail = named_field(&mut program, "tail", felt, Visibility::Private);
        let abi = program_with_contract(&mut program, vec![shown, tail], Vec::new());
        assert_eq!(abi.contract.state.len(), 1);
        assert_eq!(abi.contract.state_layout.field_count, 2);
        assert_eq!(abi.contract.state_layout.slot_count, 2);
        assert_eq!(abi.contract.state_layout.fields[1].name, "tail");
        assert_eq!(abi.contract.state_layout.fields[1].start_slot, 1);

        let mut program = Program::<u32>::new();
        let felt = felt_ty(&mut program);
        let only = named_field(&mut program, "only", felt, Visibility::Private);
        let abi = program_with_contract(&mut program, vec![only], Vec::new());
        assert!(abi.contract.state.is_empty());
        assert_eq!(abi.contract.state_layout.field_count, 1);
        assert_eq!(abi.contract.state_layout.fields[0].name, "only");
        assert_eq!(abi.contract.state_layout.slot_count, 1);
    }

    #[test]
    fn private_struct_member_used_as_state_keeps_its_manifest_range() {
        let mut program = Program::<u32>::new();
        let felt = Identifier::new(program.interner.intern_ident("Felt"), Location::default());
        let inner_name = Identifier::new(program.interner.intern_ident("Inner"), Location::default());
        let inner_ty = UncheckedType::Basic(inner_name);
        let member = Identifier::new(program.interner.intern_ident("secret"), Location::default());
        let inner = DefinitionNode::Struct(StructNode {
            name: inner_name,
            generic_parameters: Vec::new(),
            fields: [(member, StructField {
                ty: UncheckedType::Basic(felt),
                attrs: Vec::new(),
                visibility: Visibility::Private,
                comments: Vec::new(),
                location: Location::default(),
            })]
            .into_iter()
            .collect(),
            attrs: Vec::new(),
            visibility: Visibility::Public,
            comments: Vec::new(),
            location: Location::default(),
            is_generated: false,
        });
        let holder = named_field(&mut program, "holder", inner_ty, Visibility::Public);
        let abi = program_with_contract(&mut program, vec![holder], vec![inner]);

        assert_eq!(abi.contract.state.len(), 1);
        assert_eq!(abi.contract.state[0].felt_size, 1);
        assert_eq!(abi.contract.state_layout.slot_count, 1);
        let published = abi.types.iter().find(|ty| ty.name == "Inner").expect("inner type");
        assert_eq!(published.fields.len(), 1);
        assert_eq!(published.fields[0].name, "secret");
        assert_eq!(published.fields[0].felt_size, 1);
        assert_eq!(published.fields[0].visibility, crate::FieldVisibility::Private);
    }

    #[test]
    fn scalar_map_tail_manifest_uses_storage_offsets_and_width() {
        let mut program = Program::<u32>::new();
        let felt = felt_ty(&mut program);
        let balances_ty = map_ty(&mut program, 4);
        let prefix = named_field(&mut program, "prefix", felt.clone(), Visibility::Public);
        let balances = named_field(&mut program, "balances", balances_ty, Visibility::Public);
        let tail = named_field(&mut program, "tail", felt, Visibility::Public);
        let abi = program_with_contract(&mut program, vec![prefix, balances, tail], Vec::new());

        let fields = &abi.contract.state;
        assert_eq!(fields.iter().map(|field| field.felt_size).collect::<Vec<_>>(), vec![1, 20, 1]);
        assert_eq!(fields.iter().map(|field| field.offset).collect::<Vec<_>>(), vec![0, 4, 24]);
        assert_eq!(abi.contract.state_layout.slot_count, 25);
        assert_eq!(abi.contract.state_layout.fields[1].payload_offset, 3);
        assert_eq!(abi.contract.state_layout.fields[1].slot_count, 23);
        assert_eq!(abi.contract.state_layout.fields[2].start_slot, 24);
    }

    #[test]
    fn struct_type_map_field_publishes_storage_size_and_offset() {
        let mut program = Program::<u32>::new();
        let felt = felt_ty(&mut program);
        let map = map_ty(&mut program, 4);
        let prefix = named_field(&mut program, "prefix", felt.clone(), Visibility::Public);
        let balances = named_field(&mut program, "balances", map, Visibility::Public);
        let tail = named_field(&mut program, "tail", felt.clone(), Visibility::Public);
        let holder_name = Identifier::new(program.interner.intern_ident("Pocket"), Location::default());
        let holder = DefinitionNode::Struct(StructNode {
            name: holder_name,
            generic_parameters: Vec::new(),
            fields: [prefix, balances, tail].into_iter().collect(),
            attrs: Vec::new(),
            visibility: Visibility::Public,
            comments: Vec::new(),
            location: Location::default(),
            is_generated: false,
        });
        let marker = named_field(&mut program, "marker", felt, Visibility::Public);
        let abi = program_with_contract(&mut program, vec![marker], vec![holder]);
        let published = abi.types.iter().find(|ty| ty.name == "Pocket").expect("pocket type");
        assert_eq!(published.fields.iter().map(|field| field.felt_size).collect::<Vec<_>>(), vec![1, 20, 1]);
        assert_eq!(
            published.fields.iter().map(|field| field.offset_within_parent).collect::<Vec<_>>(),
            vec![0, 4, 24]
        );
        assert_eq!(published.felt_size, 25);
    }
    #[test]
    fn associated_type_map_field_uses_resolved_width() {
        let mut program = Program::<u32>::new();
        let felt = felt_ty(&mut program);
        let map = map_ty(&mut program, 4);
        let carrier_name = Identifier::new(program.interner.intern_ident("Carrier"), Location::default());
        let cells_name = Identifier::new(program.interner.intern_ident("Cells"), Location::default());
        let mut node = psy_ast::ImplNode {
            generic_parameters: Vec::new(),
            associated_types: Default::default(),
            ty: UncheckedType::Basic(carrier_name),
            body: Vec::new(),
            attrs: Vec::new(),
            comments: Vec::new(),
            location: Location::default(),
            is_generated: false,
        };
        node.associated_types.insert(
            cells_name,
            psy_ast::AssociatedTypeValue {
                ty: map,
                visibility: Visibility::Public,
                comments: Vec::new(),
                location: Location::default(),
            },
        );
        program.defs.alloc_item(DefinitionNode::Impl(node));
        let cells = UncheckedType::Path(Box::new(PathNode {
            root: Some(UncheckedType::Basic(carrier_name)),
            segments: Vec::new(),
            target: UncheckedType::Basic(cells_name),
            is_ty: true,
            location: Location::default(),
        }));
        let keyed = UncheckedType::Generic(
            Identifier::new(program.interner.intern_ident("Map"), Location::default()),
            vec![cells, felt.clone(), UncheckedType::Const(ConstValue::U32(4), Location::default())],
            Location::default(),
        );
        let field = named_field(&mut program, "cells", keyed, Visibility::Public);
        let tail = named_field(&mut program, "tail", felt, Visibility::Public);
        let abi = program_with_contract(&mut program, vec![field, tail], Vec::new());
        assert_eq!(abi.contract.state[0].felt_size, 20);
        assert_eq!(abi.contract.state[1].offset, 20);
        match &abi.contract.state[0].ty {
            TypeRef::Map { key, capacity, .. } => {
                assert_eq!(*capacity, 4);
                assert!(matches!(key.as_ref(), TypeRef::Map { capacity: 4, .. }));
            }
            other => panic!("associated map key should stay a map, got {other:?}"),
        }
    }


}

#[cfg(test)]
mod tuple_layout_tests {
    use psy_ast::{Identifier, Location};

    use super::*;

    #[test]
    fn felt_size_counts_tuple_elements() {
        let mut program = Program::<u32>::new();
        let felt = Identifier::new(program.interner.intern_ident("Felt"), Location::default());
        let u32_ident = Identifier::new(program.interner.intern_ident("u32"), Location::default());
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);

        let extractor = AbiExtractor::new("TestContract".to_string());
        let struct_nodes = BTreeMap::new();
        let mut layouts = HashMap::new();
        let tuple = UncheckedType::Tuple(vec![UncheckedType::Basic(felt), UncheckedType::Basic(u32_ident)], Location::default());

        assert_eq!(
            extractor
                .felt_size_for_type(&ctx, &tuple, &struct_nodes, &mut layouts, &mut HashSet::new(), &mut HashSet::new())
                .unwrap(),
            2
        );
    }

    #[test]
    fn cyclic_type_aliases_return_error_instead_of_stack_overflow() {
        use psy_ast::{TypeAliasNode, Visibility};

        let mut program = Program::<u32>::new();
        let a_id = program.interner.intern_ident("A");
        let b_id = program.interner.intern_ident("B");
        let loop_arr_id = program.interner.intern_ident("LoopArr");
        let atom_id = program.interner.intern_ident("Atom");
        let pair_id = program.interner.intern_ident("Pair");
        let felt_id = program.interner.intern_ident("Felt");
        let loc = Location::default();
        let alias = |name_id, ty| {
            DefinitionNode::TypeAlias(TypeAliasNode {
                name: Identifier::new(name_id, loc),
                ty,
                visibility: Visibility::Public,
                comments: vec![],
                location: loc,
            })
        };
        program.defs.alloc_item(alias(a_id, UncheckedType::Basic(Identifier::new(b_id, loc))));
        program.defs.alloc_item(alias(b_id, UncheckedType::Basic(Identifier::new(a_id, loc))));
        program.defs.alloc_item(alias(
            loop_arr_id,
            UncheckedType::Array(Box::new(UncheckedType::Basic(Identifier::new(loop_arr_id, loc))), ConstValue::U32(2), loc),
        ));
        program.defs.alloc_item(alias(atom_id, UncheckedType::Basic(Identifier::new(felt_id, loc))));
        program.defs.alloc_item(alias(
            pair_id,
            UncheckedType::Tuple(
                vec![
                    UncheckedType::Basic(Identifier::new(atom_id, loc)),
                    UncheckedType::Basic(Identifier::new(atom_id, loc)),
                ],
                loc,
            ),
        ));
        let contract_name = Identifier::new(program.interner.intern_ident("CyclicHolder"), loc);
        let contract_attr = Identifier::new(program.interner.intern_ident("contract"), loc);
        let field_name = Identifier::new(program.interner.intern_ident("bad"), loc);
        program.defs.alloc_item(DefinitionNode::Struct(StructNode {
            name: contract_name,
            generic_parameters: vec![],
            fields: [(
                field_name,
                StructField {
                    ty: UncheckedType::Basic(Identifier::new(a_id, loc)),
                    attrs: vec![],
                    visibility: Visibility::Public,
                    comments: vec![],
                    location: loc,
                },
            )]
            .into_iter()
            .collect(),
            attrs: vec![AttrNode {
                path: vec![],
                name: contract_attr,
                properties: vec![],
                location: loc,
            }],
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
            is_generated: false,
        }));

        let extractor = AbiExtractor::new("CyclicHolder".into());
        let height_err = extractor.compute_state_tree_height(&mut program).unwrap_err();
        assert!(height_err.to_string().contains("cyclic type alias"), "{height_err}");
        let err = extractor.extract_abi(&mut program, 4, &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("cyclic type alias"), "{err}");

        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let a_ty = UncheckedType::Basic(Identifier::new(a_id, loc));
        let loop_arr_ty = UncheckedType::Basic(Identifier::new(loop_arr_id, loc));
        let pair_ty = UncheckedType::Basic(Identifier::new(pair_id, loc));
        let structs = BTreeMap::new();
        let mut layouts = HashMap::new();

        assert!(extractor.unchecked_type_to_typeref(&ctx, &a_ty, &mut HashSet::new()).is_err());
        assert!(extractor.unchecked_type_to_typeref(&ctx, &loop_arr_ty, &mut HashSet::new()).is_err());
        assert!(extractor
            .type_is_map_bearing(&ctx, &a_ty, &structs, &mut HashSet::new(), &mut HashSet::new())
            .is_err());
        assert!(extractor
            .state_felt_size_for_type(&ctx, &a_ty, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new())
            .is_err());
        assert!(extractor
            .felt_size_for_named_type("A", &structs, &mut layouts, &ctx, &mut HashSet::new(), &mut HashSet::new())
            .is_err());
        assert_eq!(
            extractor
                .felt_size_for_named_type("Pair", &structs, &mut layouts, &ctx, &mut HashSet::new(), &mut HashSet::new())
                .unwrap(),
            2
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &pair_ty, &mut HashSet::new()).unwrap(),
            TypeRef::Tuple {
                elements: vec![
                    TypeRef::Primitive { name: PrimitiveTypeName::Felt },
                    TypeRef::Primitive { name: PrimitiveTypeName::Felt },
                ],
            }
        );
    }

    #[test]
    fn recursive_struct_returns_error_in_layout_and_false_for_map_check() {
        use psy_ast::Visibility;

        let mut program = Program::<u32>::new();
        let loc = Location::default();
        let node_id = program.interner.intern_ident("Node");
        let next_id = program.interner.intern_ident("next");
        let node = StructNode {
            name: Identifier::new(node_id, loc),
            generic_parameters: vec![],
            fields: [(
                Identifier::new(next_id, loc),
                StructField {
                    ty: UncheckedType::Basic(Identifier::new(node_id, loc)),
                    attrs: vec![],
                    visibility: Visibility::Public,
                    comments: vec![],
                    location: loc,
                },
            )]
            .into_iter()
            .collect(),
            attrs: vec![],
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
            is_generated: false,
        };
        let node_ty = UncheckedType::Basic(Identifier::new(node_id, loc));
        let structs = BTreeMap::from([("Node".to_string(), &node)]);
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let extractor = AbiExtractor::new("Node".into());

        let err = extractor
            .compute_struct_layout(&ctx, "Node", &structs, &mut HashMap::new(), &mut HashSet::new(), &mut HashSet::new())
            .err()
            .expect("recursive struct must fail");
        assert!(err.to_string().contains("recursive struct"), "{err}");
        assert!(!extractor
            .type_is_map_bearing(&ctx, &node_ty, &structs, &mut HashSet::new(), &mut HashSet::new())
            .unwrap());
    }

    #[test]
    fn map_array_and_tuple_size_overflows_return_errors() {
        use psy_ast::{ConstNode, ExprNode, ValueNode, Visibility};

        let mut program = Program::<u32>::new();
        let loc = Location::default();
        let max_id = program.interner.intern_ident("MAX_CAP");
        let qtr_id = program.interner.intern_ident("QTR_CAP");
        let u64_id = program.interner.intern_ident("u64");
        let felt_id = program.interner.intern_ident("Felt");
        let map_id = program.interner.intern_ident("Map");
        let map_ref_id = program.interner.intern_ident("MapRef");
        let ns_map_ref_id = program.interner.intern_ident("NamespacedMapRef");
        let array_ref_id = program.interner.intern_ident("ArrayRef");

        let max_expr = program.exprs.alloc_item(ExprNode::Value(ValueNode::IntLiteral(u64::MAX, loc)));
        let qtr_expr = program.exprs.alloc_item(ExprNode::Value(ValueNode::IntLiteral(u64::MAX / 4, loc)));
        program.defs.alloc_item(DefinitionNode::Const(ConstNode {
            name: Identifier::new(max_id, loc),
            ty: UncheckedType::Basic(Identifier::new(u64_id, loc)),
            value: max_expr,
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
        }));
        program.defs.alloc_item(DefinitionNode::Const(ConstNode {
            name: Identifier::new(qtr_id, loc),
            ty: UncheckedType::Basic(Identifier::new(u64_id, loc)),
            value: qtr_expr,
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
        }));
        let contract_name = Identifier::new(program.interner.intern_ident("OverflowContract"), loc);
        let contract_attr = Identifier::new(program.interner.intern_ident("contract"), loc);
        let huge_map = UncheckedType::Generic(
            Identifier::new(map_id, loc),
            vec![
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Basic(Identifier::new(max_id, loc)),
            ],
            loc,
        );
        program.defs.alloc_item(DefinitionNode::Struct(StructNode {
            name: contract_name,
            generic_parameters: vec![],
            fields: [(
                Identifier::new(program.interner.intern_ident("big"), loc),
                StructField {
                    ty: huge_map.clone(),
                    attrs: vec![],
                    visibility: Visibility::Public,
                    comments: vec![],
                    location: loc,
                },
            )]
            .into_iter()
            .collect(),
            attrs: vec![AttrNode {
                path: vec![],
                name: contract_attr,
                properties: vec![],
                location: loc,
            }],
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
            is_generated: false,
        }));

        let extractor = AbiExtractor::new("OverflowContract".into());
        let err = extractor.extract_abi(&mut program, 4, &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("overflow"), "{err}");

        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let structs = BTreeMap::new();
        let mut layouts = HashMap::new();
        let qtr_map = UncheckedType::Generic(
            Identifier::new(map_id, loc),
            vec![
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Basic(Identifier::new(qtr_id, loc)),
            ],
            loc,
        );
        let huge_map_ref = UncheckedType::Generic(
            Identifier::new(map_ref_id, loc),
            vec![
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Basic(Identifier::new(max_id, loc)),
            ],
            loc,
        );
        let huge_ns_ref = UncheckedType::Generic(
            Identifier::new(ns_map_ref_id, loc),
            vec![
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Basic(Identifier::new(max_id, loc)),
            ],
            loc,
        );
        let huge_arr_ref = UncheckedType::Generic(
            Identifier::new(array_ref_id, loc),
            vec![UncheckedType::Basic(Identifier::new(u64_id, loc)), UncheckedType::Basic(Identifier::new(max_id, loc))],
            loc,
        );
        let huge_arr = UncheckedType::Array(
            Box::new(UncheckedType::Basic(Identifier::new(u64_id, loc))),
            ConstValue::Felt(u64::MAX),
            loc,
        );
        let huge_tuple = UncheckedType::Tuple(vec![huge_arr.clone(), UncheckedType::Basic(Identifier::new(felt_id, loc))], loc);
        let overflow_tuple = UncheckedType::Tuple(
            vec![
                UncheckedType::Array(Box::new(UncheckedType::Basic(Identifier::new(felt_id, loc))), ConstValue::Felt(u64::MAX), loc),
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
            ],
            loc,
        );

        assert!(extractor.canonical_felt_size_and_is_map(&ctx, &huge_map, &structs, &layouts).is_err());
        assert!(extractor.state_felt_size_for_type(&ctx, &huge_map, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
        assert!(extractor.state_felt_size_for_type(&ctx, &qtr_map, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
        assert!(extractor.state_felt_size_for_type(&ctx, &huge_map_ref, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
        assert!(extractor.state_felt_size_for_type(&ctx, &huge_ns_ref, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
        assert!(extractor.state_felt_size_for_type(&ctx, &huge_arr_ref, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
        assert!(extractor.state_felt_size_for_type(&ctx, &huge_arr, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
        assert!(extractor.state_felt_size_for_type(&ctx, &huge_tuple, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
        assert!(extractor.state_felt_size_for_type(&ctx, &overflow_tuple, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
        assert!(extractor.felt_size_for_type(&ctx, &huge_arr, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
        assert!(extractor.felt_size_for_type(&ctx, &overflow_tuple, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).is_err());
    }

    #[test]
    fn duplicate_struct_definitions_are_rejected_and_instances_are_collected() {
        use psy_ast::Visibility;

        let loc = Location::default();
        let mk_struct = |program: &mut Program<u32>, name: &str, is_generated| {
            StructNode {
                name: Identifier::new(program.interner.intern_ident(name), loc),
                generic_parameters: vec![],
                fields: Default::default(),
                attrs: vec![],
                visibility: Visibility::Public,
                comments: vec![],
                location: loc,
                is_generated,
            }
        };

        let mut dup_program = Program::<u32>::new();
        let s1 = mk_struct(&mut dup_program, "Shared", false);
        let s2 = mk_struct(&mut dup_program, "Shared", false);
        dup_program.defs.alloc_item(DefinitionNode::Struct(s1));
        dup_program.defs.alloc_item(DefinitionNode::Struct(s2));
        let extractor = AbiExtractor::new("C".into());
        let height_err = extractor.compute_state_tree_height(&mut dup_program).unwrap_err();
        assert!(height_err.to_string().contains("duplicate struct name 'Shared'"), "{height_err}");
        let err = extractor.extract_abi(&mut dup_program, 4, &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("duplicate struct name 'Shared'"), "{err}");

        let mut inst_program = Program::<u32>::new();
        let inst = mk_struct(&mut inst_program, "Box<Felt>", false);
        let inst_key = inst.name.id;
        inst_program.abi_struct_instances.insert(inst_key, inst);
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut inst_program);
        let collected = extractor.collect_struct_nodes(&ctx).unwrap();
        assert!(collected.contains_key("Box<Felt>"));
        let missing = extractor
            .compute_struct_layout(&ctx, "Absent", &collected, &mut HashMap::new(), &mut HashSet::new(), &mut HashSet::new())
            .unwrap();
        assert_eq!(missing.felt_size, 0);
        assert!(missing.fields.is_empty());

        let mut dup_inst_program = Program::<u32>::new();
        let existing = mk_struct(&mut dup_inst_program, "DupInst", false);
        let inst_dup = mk_struct(&mut dup_inst_program, "DupInst", false);
        let dup_key = inst_dup.name.id;
        dup_inst_program.defs.alloc_item(DefinitionNode::Struct(existing));
        dup_inst_program.abi_struct_instances.insert(dup_key, inst_dup);
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut dup_inst_program);
        assert!(extractor.collect_struct_nodes(&ctx).is_err());
    }

    #[test]
    fn extractor_covers_paths_associated_types_methods_scopes_and_literals() {
        use psy_ast::{
            AssociatedTypeValue, ConstNode, ExprNode, FunctionNode, ImplNode, ModuleNode, PathNode, TraitImplNode, UseNode, ValueNode, Visibility,
        };
        use psy_common::FileId;

        let mut program = Program::<u32>::new();
        let loc = Location::default();
        let felt_id = program.interner.intern_ident("Felt");
        let u32_id = program.interner.intern_ident("u32");
        let owner_id = program.interner.intern_ident("Owner");
        let other_id = program.interner.intern_ident("Other");
        let assoc_id = program.interner.intern_ident("Target");
        let miss_id = program.interner.intern_ident("Missing");
        let dup_assoc_id = program.interner.intern_ident("Dup");
        let map_id = program.interner.intern_ident("Map");
        let storage_ref_id = program.interner.intern_ident("StorageRef");
        let array_ref_id = program.interner.intern_ident("ArrayRef");
        let custom_gen_id = program.interner.intern_ident("Wrap");
        let fn_name_id = program.interner.intern_ident("run");
        let root_id = program.interner.intern_ident("root");
        let sub_id = program.interner.intern_ident("sub");
        let child_id = program.interner.intern_ident("child");
        let dup_mod_id = program.interner.intern_ident("dup_mod");
        let cap_id = program.interner.intern_ident("CAP");
        let parent_cap_id = program.interner.intern_ident("PARENT_CAP");
        let self_kw = psy_ast::IdentId::SELF;
        let super_kw = psy_ast::IdentId::SUPER;
        let crate_kw = psy_ast::IdentId::CRATE;

        let cycle_path = UncheckedType::Path(Box::new(PathNode {
            root: Some(UncheckedType::Basic(Identifier::new(owner_id, loc))),
            segments: vec![],
            target: UncheckedType::Basic(Identifier::new(assoc_id, loc)),
            is_ty: true,
            location: loc,
        }));
        let trait_impl = TraitImplNode {
            associated_types: [(
                Identifier::new(assoc_id, loc),
                AssociatedTypeValue {
                    ty: UncheckedType::Basic(Identifier::new(owner_id, loc)),
                    visibility: Visibility::Public,
                    comments: vec![],
                    location: loc,
                },
            )]
            .into_iter()
            .collect(),
            generic_parameters: vec![],
            ty: UncheckedType::Basic(Identifier::new(owner_id, loc)),
            trait_ty: UncheckedType::Basic(Identifier::new(other_id, loc)),
            body: vec![],
            attrs: vec![],
            comments: vec![],
            location: loc,
            is_generated: false,
        };
        let dup_impl_a = ImplNode {
            generic_parameters: vec![],
            associated_types: [(
                Identifier::new(dup_assoc_id, loc),
                AssociatedTypeValue {
                    ty: UncheckedType::Basic(Identifier::new(felt_id, loc)),
                    visibility: Visibility::Public,
                    comments: vec![],
                    location: loc,
                },
            )]
            .into_iter()
            .collect(),
            ty: UncheckedType::Basic(Identifier::new(other_id, loc)),
            body: vec![],
            attrs: vec![],
            comments: vec![],
            location: loc,
            is_generated: false,
        };
        let mut dup_impl_b = dup_impl_a.clone();
        dup_impl_b.associated_types.insert(
            Identifier::new(miss_id, loc),
            AssociatedTypeValue {
                ty: UncheckedType::Basic(Identifier::new(felt_id, loc)),
                visibility: Visibility::Public,
                comments: vec![],
                location: loc,
            },
        );
        let non_basic_impl = ImplNode {
            generic_parameters: vec![],
            associated_types: Default::default(),
            ty: UncheckedType::Unknown,
            body: vec![],
            attrs: vec![],
            comments: vec![],
            location: loc,
            is_generated: false,
        };
        program.defs.alloc_item(DefinitionNode::TraitImpl(trait_impl));
        program.defs.alloc_item(DefinitionNode::Impl(dup_impl_a));
        program.defs.alloc_item(DefinitionNode::Impl(dup_impl_b));
        program.defs.alloc_item(DefinitionNode::Impl(non_basic_impl));

        let fn_def = program.defs.alloc_item(DefinitionNode::Function(FunctionNode {
            name: Identifier::new(fn_name_id, loc),
            generic_parameters: vec![],
            parameters: vec![],
            return_type: Some(UncheckedType::Basic(Identifier::new(felt_id, loc))),
            body: None,
            qualifier: psy_ast::Qualifier::default(),
            attrs: vec![],
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
        }));
        program.compiled_method_definitions.push(fn_def);
        program.compiled_method_widths.insert("run".to_string(), (99, 99));

        let extractor = AbiExtractor::new("Probe".into());
        let width_err = extractor
            .extract_abi(&mut program, 4, &HashMap::from([("run".to_string(), (1, true))]))
            .unwrap_err();
        assert!(width_err.to_string().contains("ABI width mismatch"), "{width_err}");
        program.compiled_method_widths.clear();
        let count_err = extractor
            .extract_abi(&mut program, 4, &HashMap::from([("extra".to_string(), (2, true))]))
            .unwrap_err();
        assert!(count_err.to_string().contains("does not match compiled declarations"), "{count_err}");

        let bad_const_expr = program.exprs.alloc_item(ExprNode::BlockExpr(psy_ast::BlockExprNode {
            stmts: vec![],
            expr: None,
            expr_comments: vec![],
            location: loc,
        }));
        let felt_expr = program.exprs.alloc_item(ExprNode::Value(ValueNode::Felt(12u32, loc)));
        let cap_const_a = program.defs.alloc_item(DefinitionNode::Const(ConstNode {
            name: Identifier::new(cap_id, Location::new(FileId(10), 0, 5)),
            ty: UncheckedType::Basic(Identifier::new(u32_id, loc)),
            value: felt_expr,
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(10), 0, 5),
        }));
        let cap_const_b = program.defs.alloc_item(DefinitionNode::Const(ConstNode {
            name: Identifier::new(cap_id, Location::new(FileId(11), 0, 5)),
            ty: UncheckedType::Basic(Identifier::new(u32_id, loc)),
            value: bad_const_expr,
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(11), 0, 5),
        }));
        let parent_const = program.defs.alloc_item(DefinitionNode::Const(ConstNode {
            name: Identifier::new(parent_cap_id, Location::new(FileId(12), 0, 5)),
            ty: UncheckedType::Basic(Identifier::new(u32_id, loc)),
            value: felt_expr,
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(12), 0, 5),
        }));
        let use_other = program.defs.alloc_item(DefinitionNode::Use(UseNode {
            visibility: Visibility::Private,
            kind: Identifier::new(crate_kw, Location::new(FileId(13), 0, 5)),
            segments: vec![],
            target: Some(Identifier::new(other_id, Location::new(FileId(13), 0, 5))),
            comments: vec![],
            location: Location::new(FileId(13), 0, 5),
        }));
        let use_unresolved = program.defs.alloc_item(DefinitionNode::Use(UseNode {
            visibility: Visibility::Private,
            kind: Identifier::new(miss_id, Location::new(FileId(13), 0, 5)),
            segments: vec![],
            target: Some(Identifier::new(cap_id, Location::new(FileId(13), 0, 5))),
            comments: vec![],
            location: Location::new(FileId(13), 0, 5),
        }));
        let use_dup_a = program.defs.alloc_item(DefinitionNode::Use(UseNode {
            visibility: Visibility::Private,
            kind: Identifier::new(crate_kw, Location::new(FileId(13), 0, 5)),
            segments: vec![Identifier::new(sub_id, Location::new(FileId(13), 0, 5))],
            target: Some(Identifier::new(cap_id, Location::new(FileId(13), 0, 5))),
            comments: vec![],
            location: Location::new(FileId(13), 0, 5),
        }));
        let use_dup_b = program.defs.alloc_item(DefinitionNode::Use(UseNode {
            visibility: Visibility::Private,
            kind: Identifier::new(crate_kw, Location::new(FileId(13), 0, 5)),
            segments: vec![Identifier::new(child_id, Location::new(FileId(13), 0, 5))],
            target: Some(Identifier::new(cap_id, Location::new(FileId(13), 0, 5))),
            comments: vec![],
            location: Location::new(FileId(13), 0, 5),
        }));

        let mk_mod = |name, file_id, defs| ModuleNode {
            name: Identifier::new(name, Location::new(FileId(file_id), 0, 40)),
            file_id: FileId(file_id),
            modules: vec![],
            inline_modules: vec![],
            definitions: defs,
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(file_id), 0, 40),
        };
        let root_mod = program.modules.add_node(mk_mod(root_id, 12, vec![parent_const]));
        let sub_mod = program.modules.add_node(mk_mod(sub_id, 10, vec![cap_const_a]));
        let child_mod = program.modules.add_node(mk_mod(child_id, 11, vec![cap_const_b]));
        let importer_mod = program.modules.add_node(mk_mod(
            other_id,
            13,
            vec![fn_def, use_other, use_unresolved, use_dup_a, use_dup_b],
        ));
        program.modules.add_child(root_mod, sub_mod);
        program.modules.add_child(root_mod, child_mod);
        program.modules.add_child(root_mod, importer_mod);
        let _ = program.modules.add_node(mk_mod(dup_mod_id, 14, vec![]));
        let _ = program.modules.add_node(mk_mod(dup_mod_id, 15, vec![]));

        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let structs = BTreeMap::new();
        let mut layouts = HashMap::new();

        assert!(extractor.resolved_path_type(&ctx, match &cycle_path { UncheckedType::Path(p) => p, _ => unreachable!() }).is_none());
        assert!(extractor.associated_type_of(&ctx, &UncheckedType::Unknown, "Target").is_none());
        assert!(extractor.associated_type_of(&ctx, &UncheckedType::Basic(Identifier::new(other_id, loc)), "Dup").is_none());
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &cycle_path, &mut HashSet::new()).unwrap(),
            TypeRef::Struct { name: "unresolved".into() }
        );
        let custom_gen = UncheckedType::Generic(Identifier::new(custom_gen_id, loc), vec![UncheckedType::Basic(Identifier::new(felt_id, loc))], loc);
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &custom_gen, &mut HashSet::new()).unwrap(),
            TypeRef::Struct { name: "Wrap".into() }
        );
        assert_eq!(
            extractor.unchecked_type_to_typeref(&ctx, &UncheckedType::Unknown, &mut HashSet::new()).unwrap(),
            TypeRef::Primitive { name: PrimitiveTypeName::Felt }
        );
        let short_map = UncheckedType::Generic(Identifier::new(map_id, loc), vec![UncheckedType::Basic(Identifier::new(felt_id, loc))], loc);
        assert!(extractor.extract_imt_map_info(&ctx, &short_map).is_none());

        let map_ty = UncheckedType::Generic(
            Identifier::new(map_id, loc),
            vec![
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Basic(Identifier::new(felt_id, loc)),
                UncheckedType::Const(ConstValue::U32(2), loc),
            ],
            loc,
        );
        let storage_bad = UncheckedType::Generic(Identifier::new(storage_ref_id, loc), vec![], loc);
        let array_ref_bad = UncheckedType::Generic(Identifier::new(array_ref_id, loc), vec![], loc);
        let gen_with_map = UncheckedType::Generic(Identifier::new(custom_gen_id, loc), vec![map_ty.clone()], loc);
        let gen_plain = UncheckedType::Generic(Identifier::new(custom_gen_id, loc), vec![UncheckedType::Basic(Identifier::new(felt_id, loc))], loc);
        let tuple_with_map = UncheckedType::Tuple(vec![map_ty.clone()], loc);
        let tuple_plain = UncheckedType::Tuple(vec![UncheckedType::Basic(Identifier::new(felt_id, loc))], loc);
        let resolved_felt_path = UncheckedType::Path(Box::new(PathNode::from_target_ty(UncheckedType::Basic(Identifier::new(felt_id, loc)))));
        assert!(!extractor.type_is_map_bearing(&ctx, &storage_bad, &structs, &mut HashSet::new(), &mut HashSet::new()).unwrap());
        assert!(!extractor.type_is_map_bearing(&ctx, &array_ref_bad, &structs, &mut HashSet::new(), &mut HashSet::new()).unwrap());
        assert!(extractor.type_is_map_bearing(&ctx, &gen_with_map, &structs, &mut HashSet::new(), &mut HashSet::new()).unwrap());
        assert!(!extractor.type_is_map_bearing(&ctx, &gen_plain, &structs, &mut HashSet::new(), &mut HashSet::new()).unwrap());
        assert!(extractor.type_is_map_bearing(&ctx, &tuple_with_map, &structs, &mut HashSet::new(), &mut HashSet::new()).unwrap());
        assert!(!extractor.type_is_map_bearing(&ctx, &tuple_plain, &structs, &mut HashSet::new(), &mut HashSet::new()).unwrap());
        assert!(!extractor.type_is_map_bearing(&ctx, &resolved_felt_path, &structs, &mut HashSet::new(), &mut HashSet::new()).unwrap());
        assert!(!extractor.type_is_map_bearing(&ctx, &cycle_path, &structs, &mut HashSet::new(), &mut HashSet::new()).unwrap());
        assert!(!extractor.type_is_map_bearing(&ctx, &UncheckedType::Unknown, &structs, &mut HashSet::new(), &mut HashSet::new()).unwrap());

        assert_eq!(extractor.state_felt_size_for_type(&ctx, &custom_gen, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 0);
        assert_eq!(extractor.state_felt_size_for_type(&ctx, &tuple_with_map, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 12);
        assert_eq!(extractor.state_felt_size_for_type(&ctx, &resolved_felt_path, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 1);
        assert_eq!(extractor.state_felt_size_for_type(&ctx, &cycle_path, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 0);
        assert_eq!(extractor.state_felt_size_for_type(&ctx, &UncheckedType::Unknown, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 0);
        assert_eq!(extractor.felt_size_for_type(&ctx, &map_ty, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 0);
        assert_eq!(extractor.felt_size_for_type(&ctx, &resolved_felt_path, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 1);
        assert_eq!(extractor.felt_size_for_type(&ctx, &cycle_path, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 0);
        assert_eq!(extractor.felt_size_for_type(&ctx, &custom_gen, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 0);
        assert_eq!(extractor.felt_size_for_type(&ctx, &UncheckedType::Unknown, &structs, &mut layouts, &mut HashSet::new(), &mut HashSet::new()).unwrap(), 0);
        drop(ctx);
        let contract_abi = extractor.extract_contract_abi(&mut program, [("run", 1u32, true)]).unwrap();
        assert_eq!(contract_abi.contract.methods.len(), 1);
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);

        let loc13 = Location::new(FileId(13), 5, 10);
        assert_eq!(extractor.find_const_in_scope(&ctx, loc13, "PARENT_CAP"), Some(felt_expr));
        assert_eq!(extractor.find_const_in_scope(&ctx, loc13, "CAP"), None);
        assert_eq!(extractor.find_const_in_scope(&ctx, Location::new(FileId(99), 0, 1), "CAP"), None);
        assert_eq!(extractor.resolve_module_path(&ctx, Some(importer_mod), &[self_kw]), Some(importer_mod));
        assert_eq!(extractor.resolve_module_path(&ctx, Some(importer_mod), &[super_kw, sub_id]), Some(sub_mod));
        assert_eq!(extractor.resolve_module_path(&ctx, Some(importer_mod), &[dup_mod_id]), None);
        assert_eq!(extractor.walk_module_segments(&ctx, sub_mod, &[self_kw, super_kw]), Some(root_mod));
        let unscoped_cap = UncheckedType::Path(Box::new(PathNode {
            root: None,
            segments: vec![],
            target: UncheckedType::Basic(Identifier::new(parent_cap_id, loc13)),
            is_ty: true,
            location: loc13,
        }));
        assert_eq!(extractor.const_len_from_type(&ctx, &unscoped_cap), Some(12));
        let super_cap = UncheckedType::Path(Box::new(PathNode {
            root: Some(UncheckedType::Basic(Identifier::new(super_kw, loc13))),
            segments: vec![UncheckedType::Basic(Identifier::new(child_id, loc13))],
            target: UncheckedType::Basic(Identifier::new(cap_id, loc13)),
            is_ty: true,
            location: loc13,
        }));
        assert_eq!(extractor.const_len_from_type(&ctx, &super_cap), None);
        let mut seen = HashSet::from(["CAP".to_string()]);
        assert_eq!(extractor.resolved_const_len(&ctx, &UncheckedType::Basic(Identifier::new(cap_id, loc13)), &mut seen), None);
        let mut seen_path = HashSet::from([format!("{:?}", match &unscoped_cap { UncheckedType::Path(p) => p, _ => unreachable!() })]);
        assert_eq!(extractor.resolved_const_len(&ctx, &unscoped_cap, &mut seen_path), None);

        assert_eq!(extractor.stringify_unchecked_type(&ctx, &UncheckedType::Const(ConstValue::Felt(5), loc)), "5");
        assert_eq!(
            extractor.stringify_unchecked_type(
                &ctx,
                &UncheckedType::Array(Box::new(UncheckedType::Basic(Identifier::new(felt_id, loc))), ConstValue::U32(3), loc)
            ),
            "[Felt; 3]"
        );
        assert_eq!(extractor.stringify_unchecked_type(&ctx, &cycle_path), "unresolved");
        #[derive(Clone)]
        struct RawFelt(&'static str);
        impl From<u32> for RawFelt {
            fn from(_: u32) -> Self {
                Self("0")
            }
        }
        impl Debug for RawFelt {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.0)
            }
        }
        assert_eq!(
            extractor.stringify_unchecked_type(
                &ctx,
                &UncheckedType::FunctionSignature(Box::new(psy_ast::FunctionSignature { parameters: vec![], return_type: None }), loc)
            ),
            "fn"
        );
        assert_eq!(literal_u64(&RawFelt("42u32")), Some(42));
        assert_eq!(literal_u64(&42u32), Some(42));
        assert_eq!(literal_u64(&RawFelt("abc")), None);
        assert_eq!(literal_u64(&RawFelt("")), None);
        assert_eq!(literal_u64(&RawFelt("99999999999999999999999999")), None);

        let mut flat_program = Program::<u32>::new();
        let flat_cap = flat_program.interner.intern_ident("FLAT");
        let flat_u32 = flat_program.interner.intern_ident("u32");
        let flat_expr = flat_program.exprs.alloc_item(ExprNode::Value(ValueNode::IntLiteral(6, loc)));
        flat_program.defs.alloc_item(DefinitionNode::Const(ConstNode {
            name: Identifier::new(flat_cap, loc),
            ty: UncheckedType::Basic(Identifier::new(flat_u32, loc)),
            value: flat_expr,
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
        }));
        let ctx_unique = DefaultVisitorContext::<u32, ()>::new(&mut flat_program);
        assert_eq!(extractor.find_const_in_scope(&ctx_unique, loc, "FLAT"), Some(flat_expr));
        drop(ctx_unique);
        flat_program.defs.alloc_item(DefinitionNode::Const(ConstNode {
            name: Identifier::new(flat_cap, loc),
            ty: UncheckedType::Basic(Identifier::new(flat_u32, loc)),
            value: flat_expr,
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
        }));
        let ctx_dup = DefaultVisitorContext::<u32, ()>::new(&mut flat_program);
        assert_eq!(extractor.find_const_in_scope(&ctx_dup, loc, "FLAT"), None);
    }

    #[test]
    fn method_input_felt_count_overflow_returns_error() {
        use psy_ast::{FunctionNode, FunctionParameter, TypeQualifier, Visibility};

        let mut program = Program::<u32>::new();
        let loc = Location::default();
        let felt_id = program.interner.intern_ident("Felt");
        let fn_id = program.interner.intern_ident("wide_params");
        let first_id = program.interner.intern_ident("first");
        let second_id = program.interner.intern_ident("second");
        let half_plus_one = (u64::MAX / 2) + 1;
        let wide_arr = UncheckedType::Array(
            Box::new(UncheckedType::Basic(Identifier::new(felt_id, loc))),
            ConstValue::Felt(half_plus_one),
            loc,
        );
        let func = FunctionNode {
            name: Identifier::new(fn_id, loc),
            parameters: vec![
                FunctionParameter::new(Identifier::new(first_id, loc), TypeQualifier::new(false, loc), wide_arr.clone(), loc),
                FunctionParameter::new(Identifier::new(second_id, loc), TypeQualifier::new(false, loc), wide_arr, loc),
            ],
            generic_parameters: vec![],
            body: None,
            return_type: None,
            qualifier: psy_ast::Qualifier::default(),
            visibility: Visibility::Public,
            attrs: vec![],
            comments: vec![],
            location: loc,
        };
        let ctx = DefaultVisitorContext::<u32, ()>::new(&mut program);
        let extractor = AbiExtractor::new("Wide".into());
        let err = extractor
            .function_to_canonical_method(&ctx, &func, 1, true, &BTreeMap::new(), &HashMap::new())
            .unwrap_err();
        assert!(err.to_string().contains("input felt count overflow"), "{err}");
    }

    #[test]
    fn compute_state_tree_height_propagates_struct_cycle_and_size_overflow() {
        use psy_ast::Visibility;

        let loc = Location::default();

        // 1. Cyclic struct layout must return Err rather than silently returning height 4.
        let mut cyclic_program = Program::<u32>::new();
        let node_id = cyclic_program.interner.intern_ident("Node");
        let next_id = cyclic_program.interner.intern_ident("next");
        let contract_attr = cyclic_program.interner.intern_ident("contract");
        cyclic_program.defs.alloc_item(DefinitionNode::Struct(StructNode {
            name: Identifier::new(node_id, loc),
            generic_parameters: vec![],
            fields: vec![(
                Identifier::new(next_id, loc),
                StructField {
                    ty: UncheckedType::Basic(Identifier::new(node_id, loc)),
                    attrs: vec![],
                    visibility: Visibility::Public,
                    comments: vec![],
                    location: loc,
                },
            )]
            .into_iter()
            .collect(),
            attrs: vec![AttrNode {
                path: vec![],
                name: Identifier::new(contract_attr, loc),
                properties: vec![],
                location: loc,
            }],
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
            is_generated: false,
        }));
        let extractor = AbiExtractor::new("Node".into());
        let cycle_err = extractor.compute_state_tree_height(&mut cyclic_program).unwrap_err();
        assert!(cycle_err.to_string().contains("recursive struct"), "{cycle_err}");

        // 2. Overflowing state footprint must return Err rather than silently returning height 4.
        let mut overflow_program = Program::<u32>::new();
        let felt_id = overflow_program.interner.intern_ident("Felt");
        let huge_id = overflow_program.interner.intern_ident("Huge");
        let a_id = overflow_program.interner.intern_ident("a");
        let b_id = overflow_program.interner.intern_ident("b");
        let overflow_contract_attr = overflow_program.interner.intern_ident("contract");
        let half_plus_one = (u64::MAX / 2) + 1;
        let huge_arr = UncheckedType::Array(
            Box::new(UncheckedType::Basic(Identifier::new(felt_id, loc))),
            ConstValue::Felt(half_plus_one),
            loc,
        );
        overflow_program.defs.alloc_item(DefinitionNode::Struct(StructNode {
            name: Identifier::new(huge_id, loc),
            generic_parameters: vec![],
            fields: vec![
                (
                    Identifier::new(a_id, loc),
                    StructField {
                        ty: huge_arr.clone(),
                        attrs: vec![],
                        visibility: Visibility::Public,
                        comments: vec![],
                        location: loc,
                    },
                ),
                (
                    Identifier::new(b_id, loc),
                    StructField {
                        ty: huge_arr,
                        attrs: vec![],
                        visibility: Visibility::Public,
                        comments: vec![],
                        location: loc,
                    },
                ),
            ]
            .into_iter()
            .collect(),
            attrs: vec![AttrNode {
                path: vec![],
                name: Identifier::new(overflow_contract_attr, loc),
                properties: vec![],
                location: loc,
            }],
            visibility: Visibility::Public,
            comments: vec![],
            location: loc,
            is_generated: false,
        }));
        let overflow_extractor = AbiExtractor::new("Huge".into());
        let overflow_err = overflow_extractor.compute_state_tree_height(&mut overflow_program).unwrap_err();
        assert!(overflow_err.to_string().contains("overflow"), "{overflow_err}");
    }
}
