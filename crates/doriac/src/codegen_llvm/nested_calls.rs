//! Functions that call themselves, with a few of their own calls inside.
//!
//! LLVM does not inline a function into itself, so a small recursive function
//! spends most of its time entering and leaving calls. Such a function is
//! therefore lowered again as a chain of nested bodies, each of which the
//! next outer one inlines. The innermost body calls the function itself.
//!
//! All these bodies share the function's one diagnostic frame. Its active word
//! lists the site of every nested call in progress, which the runtime reads
//! back as separate calls (`Activation` in doria-rt), so the call path of a
//! panic is the same as without the nesting.

use super::*;
use std::{cell::RefCell, rc::Rc};

/// How many bits of an active word number one call's site, in a frame whose
/// function record lists sites (`doria_rt::ACTIVE_SITE_BITS`).
pub(super) const ACTIVE_SITE_BITS: u32 = 12;

/// The most nested bodies one function gets. Their sites and the function's
/// own have to fit the 64-bit active word.
const MAX_DEPTH: usize = 4;

const _: () = assert!((MAX_DEPTH as u32 + 1) * ACTIVE_SITE_BITS <= u64::BITS);

/// The largest function worth nesting, in the units of
/// [`mir_validation::Recursion::size`]. A larger one spends its time in its
/// own code rather than in its calls.
const BODY_LIMIT: usize = 128;

/// How much code nesting may make of one function, in the same units.
const SIZE_LIMIT: usize = 1500;

/// What one body of a function with nested calls lowers differently.
#[derive(Clone)]
pub(super) struct NestedCalls<'ctx> {
    /// The sites of the calls around this body, already in their final bits.
    /// The function's own body has none.
    outer: Option<IntValue<'ctx>>,
    /// The next inner body, or none in the innermost, which calls the function.
    inner: Option<FunctionValue<'ctx>>,
    /// The span of every site any body has used so far, in site order.
    sites: Rc<RefCell<Vec<u64>>>,
}

/// How many bodies to nest in a function, none for one that gains nothing.
pub(super) fn depth(
    program: &mir::Program,
    function: &mir::Function,
    recursion: mir_validation::Recursion,
) -> usize {
    if recursion.calls == 0
        || recursion.size > BODY_LIMIT
        || !function.owns_diagnostic_frame()
        || function.closure.is_some()
        || function.virtual_slot.is_some()
        || function.calls_foreign_code()
        // C enters these through a frame of its own, whose active word is a span.
        || program.c_entries.contains(&function.id)
    {
        return 0;
    }
    let (mut depth, mut bodies, mut size) = (0, 1_usize, recursion.size);
    while depth < MAX_DEPTH {
        bodies = bodies.saturating_mul(recursion.calls);
        size = size.saturating_add(bodies.saturating_mul(recursion.size));
        if size > SIZE_LIMIT {
            break;
        }
        depth += 1;
    }
    depth
}

/// Lowers `function` with `depth` nested bodies.
#[allow(clippy::too_many_arguments)]
pub(super) fn define<'ctx>(
    context: &'ctx Context,
    module: &Module<'ctx>,
    target_data: &TargetData,
    program: &mir::Program,
    function: &mir::Function,
    declarations: &DeclaredProgram<'ctx>,
    optimization: &mir_validation::FunctionOptimizationFacts,
    depth: usize,
) -> Result<(), BackendError> {
    let entry = declared_function(declarations, function)?;
    let attribute = |name| {
        let kind = inkwell::attributes::Attribute::get_named_enum_kind_id(name);
        context.create_enum_attribute(kind, 0)
    };
    // Inlining the function into its innermost body would nest again.
    entry.add_attribute(AttributeLoc::Function, attribute("noinline"));

    let signature = entry.get_type();
    let mut parameters = signature.get_param_types();
    parameters.push(context.i64_type().into());
    let signature = match signature.get_return_type() {
        Some(ty) => ty.fn_type(&parameters, false),
        None => context.void_type().fn_type(&parameters, false),
    };
    let bodies = (1..=depth)
        .map(|level| {
            let body = module.add_function(
                &format!("{}.nested{level}", function_symbol(function)),
                signature,
                Some(Linkage::Internal),
            );
            apply_function_abi_attributes(context, body, function)?;
            body.add_attribute(AttributeLoc::Function, attribute("alwaysinline"));
            Ok(body)
        })
        .collect::<Result<Vec<_>, BackendError>>()?;

    let sites = Rc::new(RefCell::new(Vec::new()));
    for level in 0..=depth {
        let body = match level {
            0 => entry,
            _ => bodies[level - 1],
        };
        let nested = NestedCalls {
            outer: (level > 0)
                .then(|| body.get_last_param())
                .flatten()
                .map(BasicValueEnum::into_int_value),
            inner: bodies.get(level).copied(),
            sites: Rc::clone(&sites),
        };
        define_body(
            context,
            module,
            target_data,
            program,
            function,
            declarations,
            optimization,
            body,
            Some(nested),
        )?;
    }

    let word = context.i64_type();
    let spans = sites
        .borrow()
        .iter()
        .map(|span| word.const_int(*span, false))
        .collect::<Vec<_>>();
    let table = word.const_array(&spans);
    let global = module.add_global(
        table.get_type(),
        None,
        &format!("__doria_active_sites_{}", function.id.0),
    );
    global.set_initializer(&table);
    global.set_constant(true);
    global.set_linkage(Linkage::Private);
    let record = module
        .get_global(&callable_symbol(function))
        .ok_or_else(|| malformed_mir("a function with a frame has no callable record"))?;
    record.set_initializer(&callable_value(
        context,
        module,
        target_data,
        program,
        function,
        global.as_pointer_value(),
    ));
    Ok(())
}

impl<'ctx> NestedCalls<'ctx> {
    pub(super) fn is_nested(&self) -> bool {
        self.outer.is_some()
    }

    /// The active word that stands for `span` in this body.
    pub(super) fn active_word(
        &self,
        builder: &Builder<'ctx>,
        word: inkwell::types::IntType<'ctx>,
        span: u64,
    ) -> Result<IntValue<'ctx>, BackendError> {
        let mut sites = self.sites.borrow_mut();
        let index = sites
            .iter()
            .position(|site| *site == span)
            .unwrap_or_else(|| {
                sites.push(span);
                sites.len() - 1
            });
        let site = index as u64 + 1;
        if site >> ACTIVE_SITE_BITS != 0 {
            return Err(backend_failure("a nested function has too many sites"));
        }
        let site = word.const_int(site, false);
        match self.outer {
            Some(outer) => build(builder.build_or(outer, site, "active.sites")),
            None => Ok(site),
        }
    }
}

impl<'ctx> FunctionLowerer<'ctx, '_> {
    /// Calls `function` directly, with its arguments in `values`. `span` is the
    /// call, which is already the frame's active site.
    pub(super) fn build_direct_call(
        &self,
        function: mir::FunctionId,
        values: &mut Vec<BasicMetadataValueEnum<'ctx>>,
        span: crate::source::Span,
        name: &str,
    ) -> Result<inkwell::values::CallSiteValue<'ctx>, BackendError> {
        let callee = *self
            .functions
            .get(function.0)
            .ok_or_else(|| malformed_mir(format!("function{} does not exist", function.0)))?;
        let nested = self
            .nested_calls
            .as_ref()
            .filter(|_| function == self.function.id)
            .and_then(|nested| Some((nested, nested.inner?)));
        let Some((nested, inner)) = nested else {
            return build(self.builder.build_call(callee, values, name));
        };
        let word = self.context.i64_type();
        let site =
            nested.active_word(&self.builder, word, active_span_word(self.function, span))?;
        let shift = word.const_int(u64::from(ACTIVE_SITE_BITS), false);
        values.push(build(self.builder.build_left_shift(site, shift, "nested.sites"))?.into());
        let call = build(self.builder.build_call(inner, values, name))?;
        // The nested body wrote its own sites to the frame both share.
        self.active_site.set(None);
        self.set_active_panic_site(span)?;
        Ok(call)
    }
}
