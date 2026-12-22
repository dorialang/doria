//! PHP output read from validated MIR (Decision 0148, amendment of
//! 2026-12-18).
//!
//! MIR already records everything PHP output needs: monomorphized classes,
//! functions and methods, typed expressions, diagnostic sites, checked
//! errors and a structure plan for every function. This module writes PHP
//! from those facts alone. It names every PHP symbol from the MIR identity
//! of what it declares, rebuilds structured control flow by walking each
//! function's structure plan the way MIR validation checks it, and turns
//! checked errors into PHP exceptions.
//!
//! It writes every declaration the program uses, the compiler-known ones
//! included, and the program's entry.

pub(super) mod assertions;
mod body;
mod closures;
pub(super) mod collections;
mod defaults;
mod enums;
mod fields;
pub(super) mod foreign;
pub(super) mod host;
mod inline;
pub(super) mod mixed;
mod names;
mod places;
pub(super) mod regions;
mod runtime;
mod shared;
mod values;
mod views;

use crate::collections::{HashMap, HashSet};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

use super::diagnostic_sites::Sites;
use super::{emit_php_string_literal, php_source_location};
use crate::class_layout::ClassId;
use crate::mir::{self, FunctionId};
use crate::source::Span;

pub(super) use names::Names;

/// MIR without the shape validation guarantees, which has no PHP output:
/// what the emitter found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed(pub String);

pub(super) type Emit<T> = Result<T, Malformed>;

pub(super) fn malformed<T>(message: impl Into<String>) -> Emit<T> {
    Err(Malformed(message.into()))
}

/// The program's own PHP: its declarations and the statement that runs its
/// entry when PHP runs the file as a script.
pub(super) struct ProgramText {
    pub(super) declarations: String,
    pub(super) entry: String,
    /// Whether the program's code calls a byte intrinsic, which transfers
    /// through the shared runtime's standard I/O.
    pub(super) native_standard_io: bool,
    /// The companion's host operations and the tables the PHP host reads
    /// (`host`): every region entry, host operation, binding entry and
    /// callback with the slot records it exchanges. They follow the
    /// declarations, whose classes and enum cases they name.
    pub(super) companion: String,
    /// Whether the program runs a Unicode `String` operation
    /// (`codegen_php::unicode`).
    pub(super) uses_unicode: bool,
    /// Whether the program forms a typed array region
    /// (`regions::ARRAY_REGION_RUNTIME`).
    pub(super) uses_array_regions: bool,
    /// Whether the program holds a foreign struct or union
    /// (`c_layout::RUNTIME`).
    pub(super) uses_c_layout: bool,
    /// Whether the program builds a `CString` or `Utf16String`
    /// (`foreign::FOREIGN_STRING_RUNTIME`), which the shared runtime owns.
    pub(super) uses_foreign_strings: bool,
    /// Whether the program hands a value to C as a handle
    /// (`foreign::HANDLE_RUNTIME`).
    pub(super) uses_handles: bool,
}

/// Program-wide facts every function body reads.
pub(super) struct Context<'a> {
    pub(super) program: &'a mir::Program,
    pub(super) names: Names<'a>,
    sites: &'a RefCell<Sites>,
    /// Functions PHP never declares: compiler-owned code, the forwarding
    /// entries interface tables and covariant returns need natively, and
    /// the direct variants of adapted methods.
    skipped: HashSet<FunctionId>,
    /// For a direct variant, the method it calls without dispatch.
    direct_targets: HashMap<FunctionId, FunctionId>,
    /// Classes whose objects MIR drops after a field take consumed them:
    /// their properties are dropped and their destructor does not run.
    taken: HashSet<ClassId>,
    /// The class whose code creates each closure: its body is a static
    /// method of that class.
    closure_classes: HashMap<mir::ClosureDescriptorId, Option<ClassId>>,
    /// Properties declared with their default (see `defaults`).
    declared_defaults: HashSet<crate::class_layout::PropertyId>,
    /// Constructors PHP leaves out, whose calls do nothing (see
    /// `defaults`).
    empty_constructors: HashSet<FunctionId>,
    /// Whether no drop in the program can be observed.
    drops_unobservable: bool,
    /// Set when code calls a byte intrinsic.
    native_standard_io: Cell<bool>,
    /// Whether a construction supplies property values, whose helpers the
    /// declarations then carry.
    pub(super) supplies_property_values: Cell<bool>,
    /// Whether code runs a Unicode `String` operation, whose tables and
    /// operations the runtime then carries.
    pub(super) uses_unicode: Cell<bool>,
    /// Whether code forms a typed array region, whose class the runtime
    /// then carries.
    pub(super) uses_array_regions: Cell<bool>,
    /// Whether code holds a foreign struct or union, whose C layout codec
    /// the runtime then carries.
    pub(super) uses_c_layout: Cell<bool>,
    /// Whether code builds a foreign string.
    pub(super) uses_foreign_strings: Cell<bool>,
    /// Whether code creates or reads a handle.
    pub(super) uses_handles: Cell<bool>,
    /// Which descriptor values PHP holds in their fields (`fields`), when
    /// MIR's facts describe this program.
    escape: Option<&'a mir::escape::EscapeFacts>,
}

impl<'a> Context<'a> {
    pub(super) fn closure_descriptor(
        &self,
        id: mir::ClosureDescriptorId,
    ) -> Emit<&'a mir::ClosureDescriptor> {
        match self.program.closure_descriptors.get(id.0) {
            Some(descriptor) if descriptor.id == id => Ok(descriptor),
            _ => malformed(format!("MIR names missing closure#{}", id.0)),
        }
    }

    /// The name diagnostics give a function's frame: a closure's body is
    /// named by where the source writes the closure.
    pub(super) fn callable_name(&self, function: &mir::Function) -> Emit<String> {
        match &function.closure {
            Some(closure) => Ok(self
                .closure_descriptor(closure.descriptor)?
                .debug_identity
                .clone()),
            None => Ok(function.name.clone()),
        }
    }

    /// The class a closure's body belongs to, if any.
    pub(super) fn closure_class(&self, id: mir::ClosureDescriptorId) -> Option<ClassId> {
        self.closure_classes.get(&id).copied().flatten()
    }

    /// The PHP callable that runs a closure's body.
    pub(super) fn closure_entry_callee(&self, id: mir::ClosureDescriptorId) -> Emit<String> {
        let entry = self.names.closure_entry(id);
        Ok(match self.closure_class(id) {
            Some(class) => format!("{}::{entry}", self.names.class_symbol(class)?),
            None => entry,
        })
    }

    /// Records that code calls a byte intrinsic, so the program loads the
    /// shared runtime. Only the program's own code calls one; a standard
    /// device's transfers, which compiler-owned code writes whether or not
    /// the program uses them, are `mir::Program::operates_standard_device`.
    pub(super) fn uses_native_standard_io(&self) {
        self.native_standard_io.set(true);
    }

    pub(super) fn site(&self, span: Span) -> usize {
        self.sites.borrow_mut().register(span)
    }

    pub(super) fn function(&self, id: FunctionId) -> Emit<&'a mir::Function> {
        match self.program.functions.get(id.0) {
            Some(function) => Ok(function),
            None => malformed(format!("call names missing function#{}", id.0)),
        }
    }

    /// A static property as PHP names it on its class.
    pub(super) fn static_property(&self, id: mir::StaticId) -> Emit<String> {
        let Some(property) = self.program.statics.get(id.0) else {
            return malformed(format!("MIR names missing static#{}", id.0));
        };
        Ok(format!(
            "{}::${}",
            self.names.class_symbol(property.class)?,
            property.name
        ))
    }

    /// The PHP name of a constant: a mangled global constant, or a class
    /// constant of its class.
    /// The default PHP declares `property` of `class` with, if it declares
    /// one.
    fn declared_default(
        &self,
        class: &mir::Class,
        property: crate::class_layout::PropertyId,
    ) -> Option<&'a mir::ConstantExpression> {
        if !self.declared_defaults.contains(&property) {
            return None;
        }
        self.program
            .functions
            .get(class.constructor?.0)?
            .structure
            .property_defaults
            .get(&property)
    }

    /// Whether a call of `function` does nothing: PHP leaves the
    /// constructor out.
    pub(super) fn calls_nothing(&self, function: FunctionId) -> bool {
        self.empty_constructors.contains(&function)
    }

    /// Whether PHP declares `property` with the default `function`, a
    /// constructor, initializes it with.
    pub(super) fn declares_default(
        &self,
        function: &mir::Function,
        property: crate::class_layout::PropertyId,
    ) -> bool {
        self.declared_defaults.contains(&property)
            && function.structure.property_defaults.contains_key(&property)
    }

    pub(super) fn constant(&self, id: mir::ConstantId) -> Emit<String> {
        let Some(constant) = self.program.constants.get(id.0) else {
            return malformed(format!("MIR names missing constant#{}", id.0));
        };
        if builds_object(&constant.value) {
            return malformed(format!(
                "MIR reads constant `{}` by name, but PHP has no constant for its value",
                constant.name
            ));
        }
        Ok(match constant.class {
            Some(class) => format!(
                "{}::{}",
                self.names.class_symbol(class)?,
                names::class_constant_name(&constant.name)
            ),
            None => super::php_top_level_constant_name(&constant.name),
        })
    }

    pub(super) fn class(&self, id: ClassId) -> Emit<&'a mir::Class> {
        match self.program.classes.get(id.0) {
            Some(class) => Ok(class),
            None => malformed(format!("MIR names missing class#{}", id.0)),
        }
    }

    /// Whether PHP's own reference counting does what a statement does: it
    /// releases a value whose last use has passed, and no destructor runs.
    pub(super) fn releases(&self, function: &mir::Function, statement: &mir::Statement) -> bool {
        match statement {
            mir::Statement::DropString { .. } | mir::Statement::EndBorrow { .. } => true,
            mir::Statement::DropMixed { .. } => self.destructor_free_program(),
            mir::Statement::DropCollection { collection, .. } => {
                !self.collection_has_cleanup(*collection)
            }
            // An Error or interface value can be an object whose class has
            // cleanup.
            mir::Statement::DropError { local } => function
                .locals
                .get(local.0)
                .is_none_or(|local| !self.has_cleanup(&local.ty)),
            mir::Statement::DropClass { class, .. } => {
                self.destructor_free(*class, &mut HashSet::default())
            }
            mir::Statement::DropFunction { local, .. } => function
                .locals
                .get(local.0)
                .is_none_or(|local| !self.has_cleanup(&local.ty)),
            _ => false,
        }
    }

    /// Whether dropping an object of exactly `class` runs Doria code: the
    /// class's destructor, the cleanup of a property it declares, or its
    /// parent's cleanup. Such a class gives PHP a `__destruct` that runs
    /// that cleanup once, as MIR's drop of the object does.
    pub(super) fn owns_cleanup(&self, class: ClassId) -> bool {
        let Ok(definition) = self.class(class) else {
            return false;
        };
        definition.constructed
            && (definition.destructor.is_some()
                || definition.runtime_payload.is_some()
                || definition
                    .parent
                    .is_some_and(|parent| self.owns_cleanup(parent))
                || !self.dropped_properties(definition).is_empty())
    }

    /// The properties `class` declares whose values its cleanup drops, in
    /// declaration order. A property that retains a borrowed place owns
    /// nothing.
    pub(super) fn dropped_properties(&self, class: &'a mir::Class) -> Vec<&'a mir::Property> {
        class
            .properties
            .iter()
            .filter(|property| !property.inherited)
            .filter(|property| {
                property.borrowed_source.is_none() || !property.ty.has_move_ownership()
            })
            .filter(|property| self.has_cleanup(&property.ty))
            .collect()
    }

    /// PHP statements that run one class phase of an object's cleanup
    /// after its destructor body, as MIR's property drop does: the
    /// properties the class declares, last first, then the parent's
    /// cleanup. `$this` is the object.
    pub(super) fn phase_cleanup(&self, class: ClassId) -> Emit<Vec<String>> {
        let definition = self.class(class)?;
        let mut lines = match definition.runtime_payload {
            Some(payload) => runtime::drop_lines(payload)?,
            None => Vec::new(),
        };
        lines.extend(self
            .dropped_properties(definition)
            .into_iter()
            .rev()
            .map(|property| {
                format!(
                    "if (isset($this->{0})) {{ $__doria_property_value = $this->{0}; unset($this->{0}); __doria_drop_value($__doria_property_value); }}",
                    property.name
                )
            }));
        if definition
            .parent
            .is_some_and(|parent| self.owns_cleanup(parent))
        {
            lines.push("parent::__destruct();".into());
        }
        Ok(lines)
    }

    /// Whether dropping a value of type `ty` can run Doria code. Moving
    /// such a value out of a variable must leave the variable empty, so
    /// that the variable's own drop does not run that code a second time.
    pub(super) fn has_cleanup(&self, ty: &mir::Type) -> bool {
        match ty {
            mir::Type::Scalar(mir::ScalarType::Inline(inline))
            | mir::Type::NullableScalar(mir::ScalarType::Inline(inline)) => {
                inline::has_cleanup(*inline)
            }
            mir::Type::Scalar(_)
            | mir::Type::NullableScalar(_)
            | mir::Type::String
            | mir::Type::NullableString => false,
            mir::Type::Collection(collection) | mir::Type::NullableCollection(collection) => {
                self.collection_has_cleanup(*collection)
            }
            mir::Type::Class(class) | mir::Type::NullableClass(class) => {
                !self.destructor_free(*class, &mut HashSet::default())
            }
            mir::Type::PayloadEnum(ty) | mir::Type::NullablePayloadEnum(ty) => {
                ty.capabilities.needs_drop && !self.destructor_free_program()
            }
            // Releasing a handle is observable: a weak handle acquires
            // nothing once the last strong handle is gone, and an access
            // conflicts with another until it ends.
            ty if shared::is_handle(ty) => true,
            _ => !self.destructor_free_program(),
        }
    }

    /// Whether no drop in the program can be observed: no class has a
    /// destructor, and no value is mixed, whose shared payload a take
    /// checks it owns alone.
    pub(super) fn destructor_free_program(&self) -> bool {
        self.drops_unobservable
    }

    /// Whether dropping an object whose static class is `class` runs no
    /// destructor: neither the class nor any class derived from it has one,
    /// and neither has any object its properties own.
    fn destructor_free(&self, class: ClassId, visited: &mut HashSet<ClassId>) -> bool {
        if self.destructor_free_program() {
            return true;
        }
        if !visited.insert(class) {
            return true;
        }
        self.program
            .classes
            .iter()
            .filter(|candidate| candidate.id == class || candidate.ancestors.contains(&class))
            .all(|candidate| {
                candidate.destructor.is_none()
                    && candidate.runtime_payload.is_none()
                    && candidate
                        .properties
                        .iter()
                        .all(|property| match property.ty {
                            mir::Type::Scalar(mir::ScalarType::Inline(inline))
                            | mir::Type::NullableScalar(mir::ScalarType::Inline(inline)) => {
                                !inline::has_cleanup(inline)
                            }
                            mir::Type::Scalar(_)
                            | mir::Type::NullableScalar(_)
                            | mir::Type::String
                            | mir::Type::NullableString => true,
                            mir::Type::Class(owned) | mir::Type::NullableClass(owned) => {
                                self.destructor_free(owned, visited)
                            }
                            _ => false,
                        })
            })
    }

    /// Whether `local` of `function` holds a descriptor in its fields.
    pub(super) fn contained(&self, function: FunctionId, local: mir::LocalId) -> bool {
        self.escape
            .is_some_and(|facts| facts.contained(function, local))
    }

    /// How calls of `function` pass its parameters and receive its result.
    pub(super) fn boundary(&self, function: FunctionId) -> Option<&'a mir::escape::Boundary> {
        self.escape.and_then(|facts| facts.boundary(function))
    }

    /// Whether `function` takes parameter `position` in its fields.
    pub(super) fn passes_fields(&self, function: FunctionId, position: usize) -> bool {
        self.boundary(function)
            .is_some_and(|boundary| boundary.parameter(position))
    }

    /// Whether `function` returns its result in its fields.
    pub(super) fn returns_fields(&self, function: FunctionId) -> bool {
        self.boundary(function)
            .is_some_and(|boundary| boundary.returns)
    }

    /// How a call through a value of `function_type` passes its arguments
    /// and receives its result.
    pub(super) fn function_type_boundary(
        &self,
        function_type: mir::FunctionTypeId,
    ) -> Option<&'a mir::escape::Boundary> {
        self.escape
            .and_then(|facts| facts.function_type(function_type))
    }

    /// How a call of an interface method passes its arguments, the
    /// receiver first, and receives its result.
    pub(super) fn interface_boundary(
        &self,
        interface: mir::InterfaceTypeId,
        slot: usize,
    ) -> Option<&'a mir::escape::Boundary> {
        self.escape
            .and_then(|facts| facts.interface_method(interface, slot))
    }

    /// The function a call runs: a direct variant calls its method without
    /// dispatch.
    pub(super) fn call_target(&self, id: FunctionId) -> FunctionId {
        let mut target = id;
        while let Some(next) = self.direct_targets.get(&target) {
            target = *next;
        }
        target
    }
}

/// The helpers of a construction that supplies property values before its
/// constructor runs.
const SUPPLIED_PROPERTY_VALUES: &str = r#"
// A construction that supplies property values: the object, its supplied
// values stored, before its constructor runs.
function __doria_prepare(string $class, array $values): object
{
    $object = (new ReflectionClass($class))->newInstanceWithoutConstructor();
    foreach ($values as $property => $value) {
        $object->$property = $value;
    }
    return $object;
}

// Stores a constructor argument a property takes, and passes it on.
function __doria_forward(object $object, string $property, mixed $value): mixed
{
    $object->$property = $value;
    return $value;
}

function __doria_constructed(mixed $constructorResult, object $object): object
{
    return $object;
}

"#;

/// Writes the program's declarations and entry from validated MIR.
pub(super) fn emit(program: &mir::Program, sites: &RefCell<Sites>) -> Emit<ProgramText> {
    let names = Names::new(program)?;
    let mut skipped = HashSet::default();
    let mut direct_targets = HashMap::default();
    for function in &program.functions {
        if let Some(adapter) = function
            .method
            .as_ref()
            .and_then(|method| method.return_adapter)
        {
            // The direct variant is the implementation itself. So is the
            // adapter, unless PHP represents its result differently: then
            // PHP dispatches to the adapter (see `views`).
            if !names.adapted(adapter.implementation) {
                skipped.insert(function.id);
            }
            skipped.insert(adapter.direct);
            direct_targets.insert(adapter.direct, adapter.implementation);
        }
        if let Some(implementation) = function
            .method
            .as_ref()
            .and_then(|method| method.direct_entry_of)
        {
            // PHP calls a method without dispatch by naming its class.
            skipped.insert(function.id);
            direct_targets.insert(function.id, implementation);
        }
        if function.closure.is_some() {
            skipped.insert(function.id);
        }
        if function.is_foreign_binding() {
            // Only unsafe code calls an extern declaration's function, and
            // unsafe code runs in the native companion library.
            skipped.insert(function.id);
        }
    }
    for class in &program.classes {
        if runtime::carrier(class).is_some() {
            // The shared runtime creates the class's objects with the
            // private constructor its carrier members declare.
            skipped.extend(class.constructor);
        }
    }
    for table in &program.interface_vtables {
        for (slot, entry) in table.methods.iter().enumerate() {
            // PHP dispatches an interface method by name on the object,
            // unless it needs a view method (see `views`).
            if !views::declares_entry(&names, table, slot)
                && program
                    .functions
                    .get(entry.0)
                    .is_some_and(|function| function.method.is_none())
            {
                skipped.insert(*entry);
            }
        }
    }
    let declared_defaults = defaults::declared(program);
    let empty_constructors = defaults::empty_constructors(program, &declared_defaults);
    skipped.extend(&empty_constructors);
    let taken = program
        .functions
        .iter()
        .flat_map(|function| &function.blocks)
        .flat_map(|block| &block.statements)
        .filter_map(|statement| match statement {
            mir::Statement::DropClass {
                class,
                runs_destructor: false,
                ..
            } => Some(*class),
            _ => None,
        })
        .collect();
    let context = Context {
        program,
        names,
        sites,
        skipped,
        direct_targets,
        taken,
        closure_classes: closures::owner_classes(program)?,
        declared_defaults,
        empty_constructors,
        drops_unobservable: !program.classes.iter().any(|class| {
            class.destructor.is_some() || (class.constructed && class.runtime_payload.is_some())
        }) && !program.functions.iter().any(|function| {
            function.locals.iter().any(|local| {
                matches!(local.ty, mir::Type::Mixed | mir::Type::NullableMixed)
                    || shared::is_handle(&local.ty)
            })
        }),
        native_standard_io: Cell::new(false),
        supplies_property_values: Cell::new(false),
        uses_unicode: Cell::new(false),
        uses_array_regions: Cell::new(false),
        uses_c_layout: Cell::new(false),
        uses_foreign_strings: Cell::new(false),
        uses_handles: Cell::new(false),
        escape: fields::facts(program),
    };
    let mut declarations = String::new();
    emit_interfaces(&context, &mut declarations)?;
    for definition in &program.enums {
        emit_enum(&context, definition, &mut declarations)?;
    }
    for class in class_order(program, &context.names)? {
        emit_class(&context, class, &mut declarations)?;
    }
    views::emit_collection_views(&context, &mut declarations)?;
    closures::emit_types(&context, &mut declarations)?;
    for function in &program.functions {
        let declared = !context.skipped.contains(&function.id)
            || function
                .closure
                .as_ref()
                .is_some_and(|closure| context.closure_class(closure.descriptor).is_none());
        if function.method.is_none() && declared {
            body::emit_function(&context, function, &mut declarations)?;
            declarations.push('\n');
        }
    }
    // Code PHP runs calls an extern declaration's function through its
    // binding entry in the native companion library.
    for binding in &program.companion.bindings {
        let symbol = context
            .names
            .function_symbol(context.function(binding.function)?)?;
        declarations.push_str(&format!(
            "function {symbol}(mixed ...$arguments): mixed\n{{\n    return __DoriaCompanion::binding({}, $arguments);\n}}\n\n",
            binding.index
        ));
    }
    // Code reads a scalar or string constant by name. PHP builds no object
    // in a constant expression, so code reads such a constant's value.
    for constant in program
        .constants
        .iter()
        .filter(|constant| constant.class.is_none() && !builds_object(&constant.value))
    {
        declarations.push_str(&format!(
            "const {} = {};\n",
            super::php_top_level_constant_name(&constant.name),
            static_value(&context, &constant.value)?
        ));
    }
    // A static whose value is an object is set once every class exists,
    // in its class's scope, since only the class may reach an internal one.
    for class in &program.classes {
        let mut initializers = Vec::new();
        for property in program
            .statics
            .iter()
            .filter(|property| property.class == class.id && builds_object(&property.initializer))
        {
            initializers.push(format!(
                "    self::${} = {};\n",
                property.name,
                static_value(&context, &property.initializer)?
            ));
        }
        if !initializers.is_empty() {
            declarations.push_str(&format!(
                "(\\Closure::bind(static function (): void {{\n{}}}, null, {}::class))();\n",
                initializers.concat(),
                context.names.class_symbol(class.id)?
            ));
        }
    }
    let entry = match program.selected_entry {
        Some(entry) => emit_entry(&context, context.function(entry)?)?,
        None => String::new(),
    };
    if context.supplies_property_values.get() {
        declarations.push_str(SUPPLIED_PROPERTY_VALUES);
    }
    let callbacks = program
        .companion
        .callbacks
        .iter()
        .map(|callback| {
            context
                .names
                .function_symbol(context.function(callback.function)?)
        })
        .collect::<Emit<Vec<_>>>()?;
    let mut companion = String::new();
    host::emit(&context, &mut companion)?;
    companion.push_str(&host::tables(&context, &callbacks)?);
    Ok(ProgramText {
        declarations,
        entry,
        native_standard_io: context.native_standard_io.get(),
        companion,
        uses_unicode: context.uses_unicode.get(),
        uses_array_regions: context.uses_array_regions.get(),
        uses_c_layout: context.uses_c_layout.get(),
        uses_foreign_strings: context.uses_foreign_strings.get(),
        uses_handles: context.uses_handles.get(),
    })
}

/// Classes in an order PHP can declare them: every parent first, and every
/// class an overriding method's result names, since PHP checks that the
/// result type is covariant with the parent method's when it binds the
/// class.
fn class_order<'p>(program: &'p mir::Program, names: &Names<'p>) -> Emit<Vec<&'p mir::Class>> {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Pending,
        Placing,
        Placed,
    }
    struct Order<'p, 'n> {
        program: &'p mir::Program,
        names: &'n Names<'p>,
        states: Vec<State>,
        ordered: Vec<&'p mir::Class>,
    }
    impl<'p> Order<'p, '_> {
        fn place(&mut self, id: ClassId) -> Emit<()> {
            // A class already being placed is the class itself, or one whose
            // result names this class in turn, which no order satisfies.
            if self.states.get(id.0) != Some(&State::Pending) {
                return Ok(());
            }
            self.states[id.0] = State::Placing;
            let class = &self.program.classes[id.0];
            if let Some(parent) = class.parent {
                if self.states.get(parent.0) == Some(&State::Placing) {
                    return malformed("class hierarchy has a cycle");
                }
                self.place(parent)?;
                for result in self.override_results(id)? {
                    self.place(result)?;
                }
            }
            self.states[id.0] = State::Placed;
            self.ordered.push(class);
            Ok(())
        }

        /// The classes the results of `id`'s overriding methods name.
        fn override_results(&self, id: ClassId) -> Emit<Vec<ClassId>> {
            let mut results = Vec::new();
            for function in &self.program.functions {
                if !function
                    .method
                    .as_ref()
                    .is_some_and(|method| method.class == id && method.virtual_family.is_some())
                {
                    continue;
                }
                let mir::ReturnType::Value(ty) = function.return_type else {
                    continue;
                };
                match ty {
                    mir::Type::Class(class) | mir::Type::NullableClass(class) => {
                        results.push(class)
                    }
                    mir::Type::Scalar(mir::ScalarType::Inline(inline))
                    | mir::Type::NullableScalar(mir::ScalarType::Inline(inline))
                        if inline != crate::inline_value::InlineValueType::Pointer =>
                    {
                        results.push(self.names.inline_class(inline)?)
                    }
                    _ => {}
                }
            }
            Ok(results)
        }
    }
    let mut order = Order {
        program,
        names,
        states: vec![State::Pending; program.classes.len()],
        ordered: Vec::with_capacity(program.classes.len()),
    };
    for class in &program.classes {
        order.place(class.id)?;
    }
    Ok(order.ordered)
}

fn emit_enum(
    context: &Context<'_>,
    definition: &mir::EnumDefinition,
    output: &mut String,
) -> Emit<()> {
    if definition.payload_type().is_some() {
        return enums::emit_declaration(context, definition, output);
    }
    let symbol = context.names.enum_symbol(definition.id)?;
    let backing = match definition.backing_type {
        None => "",
        Some(crate::enums::EnumBackingType::Int) => ": int",
        Some(crate::enums::EnumBackingType::String) => ": string",
    };
    output.push_str(&format!("enum {symbol}{backing}\n{{\n"));
    for case in &definition.cases {
        let name = names::class_constant_name(&case.name);
        match &case.backing_value {
            None => output.push_str(&format!("    case {name};\n")),
            Some(crate::enums::EnumBackingValue::Int(value)) => output.push_str(&format!(
                "    case {name} = {};\n",
                values::integer_literal(*value)
            )),
            Some(crate::enums::EnumBackingValue::String(value)) => output.push_str(&format!(
                "    case {name} = {};\n",
                emit_php_string_literal(value)
            )),
        }
    }
    output.push_str("}\n\n");
    Ok(())
}

fn emit_class(context: &Context<'_>, class: &mir::Class, output: &mut String) -> Emit<()> {
    let inline = class.inline_copy_type();
    let symbol = context.names.class_symbol(class.id)?;
    let mut header = match inline {
        Some(_) => format!("final class {symbol}"),
        None => format!("class {symbol}"),
    };
    if let Some(parent) = class.parent {
        header.push_str(&format!(" extends {}", context.names.class_symbol(parent)?));
    }
    let mut interfaces = BTreeSet::new();
    if class.error_descriptor.is_some() {
        interfaces.insert("__DoriaErrorValue".to_string());
    }
    for table in &context.program.interface_vtables {
        if table.implementing_type == mir::ImplementingType::Class(class.id) {
            interfaces.insert(
                context
                    .names
                    .interface_specialization_symbol(table.interface)?,
            );
            let declaration = context
                .program
                .interface_types
                .get(table.interface.0)
                .map(|interface_type| interface_type.declaration_name.as_str());
            if declaration == Some("Displayable") {
                // The runtime displays a value through its Displayable marker.
                interfaces.insert(context.names.interface_symbol(table.interface)?);
            }
        }
    }
    if let Some(ty) = inline {
        interfaces.extend(inline::markers(ty).iter().map(|marker| marker.to_string()));
    }
    let cleanup = inline.is_none() && context.owns_cleanup(class.id);
    if cleanup {
        interfaces.insert("__DoriaOwnedObject".to_string());
    }
    if !interfaces.is_empty() {
        header.push_str(" implements ");
        header.push_str(&interfaces.into_iter().collect::<Vec<_>>().join(", "));
    }
    output.push_str(&header);
    output.push_str("\n{\n");
    if let Some(ty) = inline {
        inline::emit_members(context, ty, output)?;
    }
    if let Some(payload) = class.runtime_payload {
        runtime::emit_members(context, payload, output)?;
    }
    if let Some(carrier) = runtime::carrier(class) {
        runtime::emit_carrier_members(context, carrier, output)?;
    }
    if let Some(descriptor) = class.error_descriptor {
        let descriptor = context
            .program
            .error_descriptors
            .get(descriptor.0)
            .map_or_else(|| malformed("class names a missing error descriptor"), Ok)?;
        emit_error_contract(context, descriptor, output)?;
    }
    for property in class
        .properties
        .iter()
        .filter(|property| !property.inherited)
    {
        let hint = context
            .names
            .type_hint(&property.ty)
            .map(|hint| format!("{hint} "))
            .unwrap_or_default();
        let default = match context.declared_default(class, property.id) {
            Some(value) => format!(" = {}", defaults::write(context, value)?),
            None => String::new(),
        };
        output.push_str(&format!(
            "    {} {hint}${}{default};\n",
            super::emit_member_access(&property.access, class.source_span.source),
            property.name
        ));
    }
    for property in context
        .program
        .statics
        .iter()
        .filter(|property| property.class == class.id)
    {
        let hint = context
            .names
            .type_hint(&property.ty)
            .map(|hint| format!("{hint} "))
            .unwrap_or_default();
        let access = super::emit_member_access(&property.access, class.source_span.source);
        if builds_object(&property.initializer) {
            // PHP builds no object in a property's declaration: the value
            // is built once every class exists.
            output.push_str(&format!("    {access} static {hint}${};\n", property.name));
            continue;
        }
        let value = static_value(context, &property.initializer)?;
        output.push_str(&format!(
            "    {access} static {hint}${} = {value};\n",
            property.name
        ));
    }
    for constant in context
        .program
        .constants
        .iter()
        .filter(|constant| constant.class == Some(class.id) && !builds_object(&constant.value))
    {
        output.push_str(&format!(
            "    {} const {} = {};\n",
            super::emit_member_access(&constant.access, class.source_span.source),
            names::class_constant_name(&constant.name),
            static_value(context, &constant.value)?
        ));
    }
    for function in context.program.functions.iter().filter(|function| {
        let method = function
            .method
            .as_ref()
            .is_some_and(|method| method.class == class.id)
            && !context.skipped.contains(&function.id);
        let closure = function
            .closure
            .as_ref()
            .is_some_and(|closure| context.closure_class(closure.descriptor) == Some(class.id));
        method || closure
    }) {
        if !output.ends_with("{\n") {
            output.push('\n');
        }
        body::emit_function(context, function, output)?;
    }
    views::emit_class_views(context, class.id, output)?;
    if cleanup {
        let lines = context.phase_cleanup(class.id)?;
        if class.destructor.is_none() {
            emit_cleanup_method("public function __destruct()", &lines, output);
        }
        if context.taken.contains(&class.id) {
            emit_cleanup_method(
                "public function __doriaReleaseTaken(): void",
                &lines,
                output,
            );
        }
    }
    output.push_str("}\n\n");
    Ok(())
}

/// Whether a static's value is an object, which PHP builds only once every
/// class exists: the static is declared empty and assigned after the
/// declarations.
pub(super) fn builds_object(value: &mir::StaticValue) -> bool {
    matches!(
        value,
        mir::StaticValue::PayloadEnum(_) | mir::StaticValue::Scalar(mir::ScalarValue::Inline(_))
    )
}

/// A static value as a PHP expression.
pub(super) fn static_value(context: &Context<'_>, value: &mir::StaticValue) -> Emit<String> {
    Ok(match value {
        mir::StaticValue::Scalar(mir::ScalarValue::Integer(value)) => {
            values::integer_literal(*value)
        }
        mir::StaticValue::Scalar(mir::ScalarValue::Float(value)) => values::float_literal(*value),
        mir::StaticValue::Scalar(mir::ScalarValue::Bool(value)) => value.to_string(),
        mir::StaticValue::Scalar(mir::ScalarValue::Enum(value)) => {
            context.names.enum_case(*value)?
        }
        mir::StaticValue::String(value) => emit_php_string_literal(value),
        mir::StaticValue::Null => "null".into(),
        mir::StaticValue::Scalar(mir::ScalarValue::Inline(value)) => {
            inline::constant(context, *value)?
        }
        mir::StaticValue::PayloadEnum(value) => enums::constant(context, value)?,
        mir::StaticValue::ForeignAggregate(value) => foreign::constant(context, value),
    })
}

/// A method that runs one class phase of an object's cleanup once, with no
/// destructor body of its own.
fn emit_cleanup_method(declaration: &str, lines: &[String], output: &mut String) {
    if !output.ends_with("{\n") {
        output.push('\n');
    }
    output.push_str(&format!(
        "    {declaration}\n    {{\n        if (!__doria_begin_destroy($this, __CLASS__)) {{ return; }}\n"
    ));
    for line in lines {
        output.push_str(&format!("        {line}\n"));
    }
    output.push_str("    }\n");
}

/// The error contract every Doria Error class offers the PHP runtime: its
/// descriptor and the origin a throw records. An AssertionError also offers
/// the facts its descriptor projects, in the descriptor's slot order, which
/// the test outcome record reads.
fn emit_error_contract(
    context: &Context<'_>,
    descriptor: &mir::ErrorDescriptor,
    output: &mut String,
) -> Emit<()> {
    output.push_str(&format!(
        "    private int $__doriaErrorOrigin = 0;
    private string $__doriaErrorCallable = \"main\";
    public static function __doriaErrorType(): __DoriaErrorDescriptor
    {{
        return __doria_error_descriptor({}, {});
    }}
    public function __doriaErrorDescriptor(): __DoriaErrorDescriptor
    {{
        return self::__doriaErrorType();
    }}
    public function __doriaEnsureErrorOrigin(int $origin, string $callable): void
    {{
        if ($this->__doriaErrorOrigin === 0) {{ $this->__doriaErrorOrigin = $origin; $this->__doriaErrorCallable = $callable; }}
    }}
    public function __doriaErrorOrigin(): int
    {{
        return $this->__doriaErrorOrigin;
    }}
    public function __doriaErrorCallable(): string
    {{
        return $this->__doriaErrorCallable;
    }}

",
        emit_php_string_literal(&descriptor.type_name),
        descriptor.io_transferred_byte_count_property.is_some(),
    ));
    if let Some(assertion) = &descriptor.assertion {
        let facts = assertion
            .fact_properties
            .iter()
            .map(|property| {
                let class = context.class(property.class)?;
                class
                    .properties
                    .get(property.index)
                    .map(|definition| format!("$this->{}", definition.name))
                    .map_or_else(|| malformed("assertion facts name a missing property"), Ok)
            })
            .collect::<Emit<Vec<_>>>()?;
        output.push_str(&format!(
            "    public function __doriaAssertionFacts(): array\n    {{\n        return [{}];\n    }}\n\n",
            facts.join(", ")
        ));
    }
    Ok(())
}

/// The PHP interfaces of the program's interface types: one marker per
/// declaration, which extends the markers of its ancestors, and one per
/// specialization, which extends its declaration's marker. PHP binds an
/// interface only after the interfaces it extends, so every marker follows
/// the markers it names. Error and Displayable keep the runtime's markers.
fn emit_interfaces(context: &Context<'_>, output: &mut String) -> Emit<()> {
    let program = context.program;
    let predeclared = |name: &str| matches!(name, "Error" | "Displayable");
    // Each declaration's marker and the markers it extends.
    let mut parents: std::collections::BTreeMap<String, BTreeSet<String>> =
        std::collections::BTreeMap::new();
    for interface in &program.interface_types {
        let marker = context.names.interface_symbol(interface.id)?;
        let entry = parents.entry(marker.clone()).or_default();
        if predeclared(&interface.declaration_name) {
            continue;
        }
        for ancestor in &interface.ancestors {
            let parent = context.names.interface_symbol(*ancestor)?;
            if parent != marker {
                entry.insert(parent);
            }
        }
    }
    let predeclared_markers = program
        .interface_types
        .iter()
        .filter(|interface| predeclared(&interface.declaration_name))
        .map(|interface| context.names.interface_symbol(interface.id))
        .collect::<Emit<BTreeSet<_>>>()?;
    let mut written = predeclared_markers.clone();
    fn write(
        marker: &str,
        parents: &std::collections::BTreeMap<String, BTreeSet<String>>,
        written: &mut BTreeSet<String>,
        visiting: &mut BTreeSet<String>,
        output: &mut String,
    ) -> Emit<()> {
        if written.contains(marker) {
            return Ok(());
        }
        if !visiting.insert(marker.to_string()) {
            return malformed(format!("interface {marker} extends itself"));
        }
        let extends = parents.get(marker).cloned().unwrap_or_default();
        for parent in &extends {
            write(parent, parents, written, visiting, output)?;
        }
        let clause = if extends.is_empty() {
            String::new()
        } else {
            format!(
                " extends {}",
                extends.into_iter().collect::<Vec<_>>().join(", ")
            )
        };
        output.push_str(&format!("interface {marker}{clause} {{}}\n"));
        written.insert(marker.to_string());
        Ok(())
    }
    let mut visiting = BTreeSet::new();
    for marker in parents.keys() {
        write(marker, &parents, &mut written, &mut visiting, output)?;
    }
    for interface in &program.interface_types {
        if interface.id == mir::InterfaceTypeId::ERROR {
            continue;
        }
        output.push_str(&format!(
            "interface {} extends {} {{}}\n",
            context
                .names
                .interface_specialization_symbol(interface.id)?,
            context.names.interface_symbol(interface.id)?
        ));
    }
    output.push('\n');
    Ok(())
}

/// Runs the entry when PHP runs this file as a script. A file another PHP
/// script includes declares the program and runs nothing.
fn emit_entry(context: &Context<'_>, entry: &mir::Function) -> Emit<String> {
    // An entry that declares a parameter receives the program's arguments.
    let arguments = match entry.params.len() - usize::from(entry.receiver_mode.is_some()) {
        0 => "",
        1 => "array_slice($_SERVER['argv'] ?? [], 1)",
        _ => return malformed("an entry declares more than one parameter"),
    };
    let invocation = format!("{}({arguments})", context.names.function_symbol(entry)?);
    let run = match entry.return_type {
        // The entry returns the process status, from 0 through 125; any
        // other value panics at the entry (P1111).
        mir::ReturnType::Value(mir::Type::Scalar(mir::ScalarType::Integer(_))) => {
            let span = entry.source_span;
            context.site(span);
            format!(
                "exit(__doria_process_status({invocation}, {}, {}, {}));",
                location(span, span.start),
                location(span, span.end),
                emit_php_string_literal(&context.callable_name(entry)?),
            )
        }
        _ => format!("{invocation};"),
    };
    Ok(format!(
        "if (isset($_SERVER['SCRIPT_FILENAME']) && realpath($_SERVER['SCRIPT_FILENAME']) === __FILE__) {{\n    {run}\n}}\n"
    ))
}

/// PHP helpers PHP output from MIR calls on values.
pub(super) const RUNTIME: &str = r#"function __doria_process_status(int $status, int $start, int $end, string $callable): int
{
    if ($status >= 0 && $status <= 125) { return $status; }
    // The entry has returned, so its frame is the one the panic names.
    $site = __doria_diagnostic_site($start, $end);
    [$path, , $offset] = __doria_source_location($start);
    [, , $finish] = __doria_source_location($end);
    __doria_panic("P1111", $start, $end, null, $callable, ["status" => [1, $status]], null,
        [[$callable, $path, $offset, $finish, $site["line"]]]);
}

function __doria_string_hash(string $text): int
{
    return unpack('J', hash('fnv1a64', $text, true))[1];
}

// The first of its arguments, once PHP has evaluated them all in order: a
// value held in its fields evaluates its later fields this way when they run
// code (see `fields`).
function __doria_first(mixed $value): mixed
{
    return $value;
}

// Code MIR proves unreachable ran.
function __doria_unreachable(): never
{
    throw new LogicException("compiler invariant violated: unreachable code ran");
}

// A fresh slot holding `$value`, for a writable argument that names no place.
function &__doria_value_slot(mixed $value): mixed
{
    return $value;
}

// Waits for one terminal event: `$kind` is the runtime's wait kind and
// `$instant` the duration or deadline it waits for.
function __doria_terminal_await_event(int $generation, int $kind, ?object $instant, ?object $cancellation): int
{
    return __doria_terminal_runtime()->dr_v1_terminal_await_event($generation, $kind,
        $instant === null ? 0 : $instant->__doriaLowWord(),
        $instant === null ? 0 : $instant->__doriaHighWord(),
        $cancellation?->__doriaCancellationState());
}

// Doria reads a number from text trimmed of Unicode white space: an optional
// sign and decimal digits for an integer that fits int.
function __doria_parse_int(string $text): ?int
{
    $text = preg_replace('/^\p{White_Space}+|\p{White_Space}+$/u', '', $text) ?? $text;
    if (preg_match('/^([+-]?)0*([0-9]+)$/', $text, $parts) !== 1) { return null; }
    [, $sign, $digits] = $parts;
    $limit = $sign === '-' ? '9223372036854775808' : '9223372036854775807';
    if (strlen($digits) > 19 || (strlen($digits) === 19 && strcmp($digits, $limit) > 0)) { return null; }
    return $sign === '-' ? ($digits === '9223372036854775808' ? PHP_INT_MIN : -(int) $digits) : (int) $digits;
}

// A float in decimal or exponent form, or infinity or NaN by name.
function __doria_parse_float(string $text): ?float
{
    $text = preg_replace('/^\p{White_Space}+|\p{White_Space}+$/u', '', $text) ?? $text;
    if (preg_match('/^([+-]?)(inf|infinity|nan)$/i', $text, $parts) === 1) {
        $value = strtolower($parts[2]) === 'nan' ? NAN : INF;
        return $parts[1] === '-' ? -$value : $value;
    }
    if (preg_match('/^[+-]?([0-9]+\.?[0-9]*|\.[0-9]+)([eE][+-]?[0-9]+)?$/', $text) !== 1) { return null; }
    return (float) $text;
}
"#;

/// A source location as the PHP runtime reads it.
pub(super) fn location(span: Span, offset: usize) -> u64 {
    php_source_location(span, offset)
}
