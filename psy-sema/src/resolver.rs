use psy_ast::{IdentId, Identifier, ModuleId, PathNode, UncheckedType, UseNode, VisitorContext};
use psy_vm::dpn::ops::context_trait::ContextFelt;

use crate::{CheckedPathNode, Error, Implementer, Result, ScopeKind, TypeChecker, TypeCheckerVisitorContext, TypeId, TypeKey};

#[derive(Debug)]
pub struct ResolverCtxt {}

impl ResolverCtxt {
    pub fn new() -> Self {
        Self {}
    }
}

impl<F: Clone + From<u32> + ContextFelt, C> TypeChecker<F, C> {
    pub fn resolve_path(&mut self, path: &PathNode, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<CheckedPathNode> {
        let _current_module_id = ctx.symbols.current_module_id().unwrap();
        let is_function = !path.is_ty && ctx.expected_signature().is_some();

        let mut src_module = match path.root.as_ref() {
            Some(ty) => match ty {
                UncheckedType::Basic(path) if let Ok(module) = self.resolve_module(&path, ctx) => module,
                _ => {
                    if let Some((impl_ty, trait_ty, _)) = ty.as_trait_cast() {
                        let trait_type_id = self.typecheck(trait_ty, ctx)?;
                        let impl_ty_id = self.typecheck(impl_ty, ctx)?;

                        let type_variable_constraints = ctx.symbols[impl_ty_id]
                            .as_type_variable()
                            .map(|type_variable| type_variable.constraints.clone());
                        let satisfies = match type_variable_constraints.as_deref() {
                            Some(constraints) => {
                                let trait_poly = self.poly_of(trait_type_id, ctx);
                                constraints.iter().copied().any(|constraint| {
                                    self.poly_of(constraint, ctx) == trait_poly
                                        && self.satisfies_constraint(constraint, trait_type_id, ctx)
                                })
                            }
                            None => self.implements_trait(impl_ty_id, trait_type_id, ctx),
                        };

                        if !ctx.symbols[trait_type_id].is_trait() || !satisfies {
                            return Err(Error::TypeMismatch {
                                location: path.location,
                                expected: match type_variable_constraints {
                                    Some(constraints) => constraints,
                                    None => self
                                        .implemented_traits(impl_ty_id, ctx)
                                        .into_iter()
                                        .map(|(trait_poly_ty, _)| trait_poly_ty)
                                        .collect(),
                                },
                                found: trait_type_id,
                            });
                        }

                        if !path.segments.is_empty() {
                            let segment = path.segments[0].basic_target().ok_or(Error::InvalidPathSegment {
                                location: path.segments[0].location(),
                                segment: format!("{:?}", path.segments[0]),
                            })?;
                            let mut root_ty_id = self.find_member(impl_ty_id, Some(trait_type_id), Some(segment.location), segment, None, ctx)?;
                            let root_ty_id_clone = root_ty_id;
                            for segment in path.segments.iter().skip(1) {
                                let segment = segment.basic_target().ok_or(Error::InvalidPathSegment {
                                    location: segment.location(),
                                    segment: format!("{:?}", segment),
                                })?;
                                root_ty_id = self.find_member(root_ty_id, None, Some(segment.location), segment, None, ctx)?;
                            }

                            let path_target = path.target.basic_target().ok_or(Error::InvalidPathSegment {
                                location: path.segments[0].location(),
                                segment: format!("{:?}", path.segments[0]),
                            })?;
                            let member_ty_id =
                                self.find_member_with_flags(root_ty_id, None, Some(path_target.location), path_target, None, is_function, ctx)?;

                            return Ok(CheckedPathNode::new(
                                None,
                                Some(root_ty_id_clone),
                                Some(path_target.id),
                                path.clone(),
                                self.substitute_all(member_ty_id, ctx)?,
                                None,
                                path.location,
                            ));
                        } else {
                            let path_target = path.target.basic_target().ok_or(Error::InvalidPathSegment {
                                location: path.location,
                                segment: format!("{:?}", path.target),
                            })?;
                            let member_ty_id = self.find_member_with_flags(
                                impl_ty_id,
                                Some(trait_type_id),
                                Some(path_target.location),
                                &path_target,
                                None,
                                is_function,
                                ctx,
                            )?;
                            return Ok(CheckedPathNode::new(
                                None,
                                Some(impl_ty_id),
                                Some(path_target.id),
                                path.clone(),
                                self.substitute_all(member_ty_id, ctx)?,
                                Some(self.substitute_all(trait_type_id, ctx)?),
                                path.location,
                            ));
                        };
                    }

                    let path_target = path.target.basic_target().ok_or(Error::InvalidPathSegment {
                        location: path.location,
                        segment: format!("{:?}", path.target),
                    })?;

                    let mut root_type_id = self.typecheck(ty, ctx)?;
                    let root_type_id_clone = root_type_id;
                    let mut resolved_trait_ty = None;
                    if path.segments.is_empty() {
                        if let Some(active) = self.active_trait_impl_tys.last() {
                            if root_type_id == active.impl_ty {
                                if let Some(&assoc_ty) = active.associated_types.get(&path_target.id) {
                                    let active_trait_ty = active.trait_ty;
                                    if path.is_ty || ctx.symbols[assoc_ty].visibility().is_public() {
                                        return Ok(CheckedPathNode::new(
                                            None,
                                            Some(root_type_id_clone),
                                            Some(path_target.id),
                                            path.clone(),
                                            self.substitute_all(assoc_ty, ctx)?,
                                            Some(self.substitute_all(active_trait_ty, ctx)?),
                                            path.location,
                                        ));
                                    }
                                    return Err(Error::MemberNotPublic {
                                        location: path.location,
                                        ty: root_type_id,
                                        field: path_target.id,
                                    });
                                }
                            }
                        }

                        if let Some(constraints) = ctx.symbols[root_type_id].as_type_variable().map(|tv| tv.constraints.clone()) {
                            let matching_traits: Vec<TypeId> = constraints
                                .into_iter()
                                .filter(|&trait_type_id| {
                                    let trait_scope_id = ctx.symbols[trait_type_id].scope_id();
                                    ctx.symbols[trait_scope_id].types.get::<TypeKey>(&path_target.id.into()).is_some()
                                })
                                .collect();
                            if matching_traits.len() == 1 {
                                resolved_trait_ty = Some(self.substitute_all(matching_traits[0], ctx)?);
                            }
                        }
                    }

                    for segment in path.segments.iter() {
                        let segment = segment.basic_target().ok_or(Error::InvalidPathSegment {
                            location: segment.location(),
                            segment: format!("{:?}", segment),
                        })?;
                        root_type_id = self.find_member(root_type_id, None, Some(segment.location), segment, None, ctx)?;
                    }
                    let type_id = if let Some(trait_ty) = resolved_trait_ty {
                        let method_type_id =
                            self.find_member(root_type_id, Some(trait_ty), Some(path.location), path_target.id, None, ctx)?;
                        if !path.is_ty
                            && !ctx.symbols[method_type_id].visibility().is_public()
                            && !ctx.symbols.is_in_same_module(ctx.symbols[method_type_id].scope_id())
                            && ctx.symbols[ctx.symbols[method_type_id].scope_id()].kind != ScopeKind::TraitMethod
                        {
                            return Err(Error::MemberNotPublic {
                                location: path.location,
                                ty: root_type_id,
                                field: path_target.id,
                            });
                        }
                        method_type_id
                    } else {
                        self.resolve_member_type(path, root_type_id, path_target.id, ctx)?
                    };
                    return Ok(CheckedPathNode::new(
                        None,
                        Some(root_type_id_clone),
                        Some(path_target.id),
                        path.clone(),
                        self.substitute_all(type_id, ctx)?,
                        resolved_trait_ty,
                        path.location,
                    ));
                }
            },
            None => {
                if !path.segments.is_empty() {
                    return Err(Error::InvalidPathSegment {
                        location: path.segments[0].location(),
                        segment: format!("{:?}", path.segments[0]),
                    });
                }

                if !path.target.is_basic() {
                    let type_id = self.typecheck(&path.target, ctx)?;
                    return Ok(CheckedPathNode::new(
                        None,
                        None,
                        None,
                        path.clone(),
                        self.substitute_all(type_id, ctx)?,
                        None,
                        path.location,
                    ));
                }

                let path_target = path.target.as_basic().unwrap();
                if let Some(var_id) = ctx.symbols.get_variable(None, path_target) {
                    return Ok(CheckedPathNode::new(
                        Some(var_id),
                        None,
                        Some(path_target.id),
                        path.clone(),
                        self.substitute_all(ctx.symbols[var_id].ty, ctx)?,
                        None,
                        path.location,
                    ));
                }
                let type_id = if !is_function {
                    ctx.symbols.get_type_id(None, path_target).ok_or_else(|| Error::UnresolvedType {
                        location: path.location,
                        resolved_type: path_target.id,
                    })?
                } else {
                    let mut current_scope = ctx.symbols.current_scope_id();
                    let name_key: TypeKey = path_target.id.into();
                    let mut found_type_id: Option<TypeId> = None;

                    while let Some(scope_id) = current_scope {
                        let type_id_opt = ctx.symbols[scope_id].types.get(&name_key).cloned();
                        if let Some(type_id) = type_id_opt {
                            if let Some(func) = ctx.symbols[type_id].as_function().cloned() {
                                if self.does_function_match_expected_signature(&func, ctx) || !func.generic_parameters.is_empty() {
                                    found_type_id = Some(type_id);
                                    break;
                                }
                            }
                        }
                        current_scope = ctx.symbols[scope_id].parent;
                    }

                    found_type_id.ok_or_else(|| Error::UnresolvedType {
                        location: path.location,
                        resolved_type: path_target.id,
                    })?
                };
                return Ok(CheckedPathNode::new(
                    None,
                    None,
                    Some(path_target.id),
                    path.clone(),
                    self.substitute_all(type_id, ctx)?,
                    None,
                    path.location,
                ));
            }
        };

        for (i, segment) in path.segments.iter().enumerate() {
            // only last segment and target can be generic
            match segment {
                UncheckedType::Basic(segment_name) => {
                    if let Some(&target_module_id) = ctx.symbols[src_module]
                        .children
                        .iter()
                        .find(|&&id| ctx.symbols[id].name == segment_name.id)
                    {
                        if !ctx.symbols[target_module_id].visibility.is_public() {
                            return Err(Error::ModuleNotPublic {
                                location: path.location,
                                module: ctx.symbols[target_module_id].name.id,
                            });
                        }
                        src_module = target_module_id;
                    } else {
                        let mut root_ty_id = self.resolve_module_type(path, src_module, segment, ctx)?;
                        let root_ty_id_clone = root_ty_id;

                        for segment in path.segments.iter().skip(i + 1) {
                            let segment = segment.basic_target().ok_or(Error::InvalidPathSegment {
                                location: segment.location(),
                                segment: format!("{:?}", segment),
                            })?;
                            root_ty_id = self.find_member(root_ty_id, None, Some(segment.location), segment, None, ctx)?;
                        }
                        if !path.target.is_basic() {
                            return Err(Error::InvalidPathSegment {
                                location: path.target.location(),
                                segment: format!("{:?}", path.target),
                            });
                        }
                        let target_id = path.target.as_basic().unwrap().id;
                        let type_id = self.resolve_member_type(path, root_ty_id, target_id, ctx)?;
                        return Ok(CheckedPathNode::new(
                            None,
                            Some(root_ty_id_clone),
                            Some(target_id),
                            PathNode {
                                root: Some(segment.clone()),
                                segments: path.segments.iter().skip(i + 1).cloned().collect(),
                                target: path.target.clone(),
                                is_ty: path.is_ty,
                                location: path.location,
                            },
                            self.substitute_all(type_id, ctx)?,
                            None,
                            path.location,
                        ));
                    }
                }
                UncheckedType::Path(_) => {
                    return Err(Error::InvalidPathSegment {
                        location: segment.location(),
                        segment: format!("{:?}", segment),
                    });
                }
                _ => {
                    if i != path.segments.len() - 1 {
                        return Err(Error::InvalidPathSegment {
                            location: segment.location(),
                            segment: format!("{:?}", segment),
                        });
                    }

                    let root_type_id = self.resolve_module_type(path, src_module, segment, ctx)?;

                    if !path.target.is_basic() {
                        return Err(Error::InvalidPathSegment {
                            location: path.target.location(),
                            segment: format!("{:?}", path.target),
                        });
                    }
                    let target_id = path.target.as_basic().unwrap().id;
                    let type_id = self.resolve_member_type(path, root_type_id, target_id, ctx)?;
                    return Ok(CheckedPathNode::new(
                        None,
                        Some(root_type_id),
                        Some(target_id),
                        PathNode {
                            root: Some(segment.clone()),
                            segments: vec![],
                            target: path.target.clone(),
                            is_ty: path.is_ty,
                            location: path.location,
                        },
                        self.substitute_all(type_id, ctx)?,
                        None,
                        path.location,
                    ));
                }
            }
        }

        let type_id = self.resolve_module_type(path, src_module, &path.target, ctx)?;
        return Ok(CheckedPathNode::new(
            None,
            None,
            path.target.as_basic().map(|t| t.id),
            PathNode {
                root: None,
                segments: vec![],
                target: path.target.clone(),
                is_ty: path.is_ty,
                location: path.location,
            },
            self.substitute_all(type_id, ctx)?,
            None,
            path.location,
        ));
    }

    pub fn resolve_use(&self, use_path: &UseNode, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<Vec<(TypeKey, TypeId)>> {
        let top_module_id = self.resolve_module(&use_path.kind, ctx)?;
        ctx.add_module_reference(top_module_id, use_path.kind.location, false);

        let target_parent_module_id = use_path.segments.iter().try_fold(top_module_id, |module_id, segment| {
            Self::traverse_path_segment(module_id, segment, use_path, ctx)
        })?;

        let scope_id = ctx.symbols[target_parent_module_id].scope_id;

        match use_path.target {
            Some(target) => {
                // If target is a type, then we need to check if it is public
                if let Some((key, &type_id)) = ctx.symbols[scope_id].types.get_key_value::<TypeKey>(&target.id.into()) {
                    if !key.visibility.is_public() || !ctx.symbols[type_id].visibility().is_public() {
                        return Err(Error::TypeNotPublic {
                            location: use_path.location,
                            ty: type_id,
                        });
                    }
                    return Ok(vec![(key.clone(), type_id)]);
                }
                // Else target is a module.
                match Self::traverse_path_segment(target_parent_module_id, &target, use_path, ctx) {
                    // Return if it is visible to current module
                    Ok(_) => Ok(vec![]),
                    Err(_) => Err(Error::ModuleNotPublic {
                        location: use_path.location,
                        module: target.id,
                    }),
                }
            }
            None => Ok(ctx.symbols[scope_id]
                .types
                .iter()
                .filter_map(|(k, &id)| (k.visibility.is_public() && ctx.symbols[id].visibility().is_public()).then_some((k.clone(), id)))
                .collect()),
        }
    }

    fn traverse_path_segment(
        parent_module_id: ModuleId,
        segment: &Identifier,
        use_path: &UseNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<ModuleId> {
        if let Some(target_module_id) = ctx.symbols[parent_module_id]
            .children
            .iter()
            .find(|&&id| ctx.symbols[id].name == segment.id)
            .copied()
        {
            if ctx.symbols.is_module_visible(target_module_id) {
                ctx.add_module_reference(target_module_id, segment.location, false);
                Ok(target_module_id)
            } else {
                Err(Error::ModuleNotPublic {
                    location: use_path.location,
                    module: segment.id,
                })
            }
        } else {
            Err(Error::ModuleNotFound {
                location: use_path.location,
                module: segment.id,
            })
        }
    }

    pub fn resolve_module(&self, module: &Identifier, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<ModuleId> {
        let _current_module_id = ctx.symbols.current_module_id().unwrap();
        Ok(match module.id {
            IdentId::SELF => _current_module_id,
            IdentId::CRATE => {
                let mut root_id = _current_module_id;
                while let Some(parent) = ctx.symbols[root_id].parent {
                    root_id = parent;
                }
                root_id
            }
            IdentId::SUPER => ctx.symbols[_current_module_id]
                .parent
                .ok_or(Error::NoParentModule { location: module.location })?,
            name => ctx
                .symbols
                .modules()
                .iter()
                .position(|x| x.name == name && ctx.symbols.is_module_visible(x.id))
                .map(ModuleId)
                // Workaround: passing check for USE node
                // .filter(|&id| ctx.symbols[current_module_id].children.contains(&id))
                .ok_or(Error::ModuleNotFound {
                    location: module.location,
                    module: name,
                })?,
        })
    }

    pub fn resolve_member_type(
        &mut self,
        path: &PathNode,
        root: TypeId,
        target: IdentId,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId> {
        // let scope_id = ctx.symbols[root].scope_id();
        // if let Some(&type_id) =
        // ctx.symbols[scope_id].types.get::<TypeKey>(&target.into()) {
        //     if !ctx.symbols[type_id].visibility().is_public() {
        //         return Err(Error::TypeNotPublic {
        //             location: path.location,
        //             ty: type_id,
        //         });
        //     }
        //     return Ok(type_id);
        // }

        let method_type_id = self.find_member(root, None, Some(path.location), target, None, ctx)?;
        // Type-position paths (for example `T::RefType`) can legitimately resolve
        // to concrete private impl details, so don't reject them here.
        if path.is_ty {
            return Ok(method_type_id);
        }
        if !ctx.symbols[method_type_id].visibility().is_public()
            && !ctx.symbols.is_in_same_module(ctx.symbols[method_type_id].scope_id())
            && ctx.symbols[ctx.symbols[method_type_id].scope_id()].kind != ScopeKind::TraitMethod
        {
            return Err(Error::MemberNotPublic {
                location: path.location,
                ty: root,
                field: target,
            });
        }
        return Ok(method_type_id);
    }

    pub fn resolve_module_type(
        &mut self,
        path: &PathNode,
        module: ModuleId,
        ty: &UncheckedType,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId> {
        let scope_id = ctx.symbols[module].scope_id;
        if let UncheckedType::Generic(name, generic_parameters, location) = ty {
            // Generic arguments live in the caller's lexical scope, not inside the target module.
            let checked_generic_args = generic_parameters
                .iter()
                .map(|param| self.typecheck(param, ctx))
                .collect::<Result<Vec<TypeId>>>()?;

            ctx.symbols.enter_scope(scope_id);
            let underlying = ctx.symbols.get_type_id(Some(scope_id), name);
            ctx.symbols.exit_scope();

            let underlying_type_id = underlying.ok_or(Error::UnresolvedType {
                location: *location,
                resolved_type: name.id,
            })?;
            if !ctx.symbols[underlying_type_id].visibility().is_public() {
                return Err(Error::TypeNotPublic {
                    location: path.location,
                    ty: underlying_type_id,
                });
            }
            return self.instantiate_generic_named_type(underlying_type_id, checked_generic_args, *location, ctx);
        }

        ctx.symbols.enter_scope(scope_id);
        let type_id = self.typecheck(ty, ctx);
        ctx.symbols.exit_scope();
        let type_id = type_id?;
        if !ctx.symbols[type_id].visibility().is_public() {
            return Err(Error::TypeNotPublic {
                location: path.location,
                ty: type_id,
            });
        }
        Ok(type_id)
    }
}
