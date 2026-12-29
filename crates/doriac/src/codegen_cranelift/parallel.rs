//! Translates functions to machine code on every available core.
//!
//! A function's code depends only on the program and on what the module had
//! declared before any function was lowered. Each function therefore works on
//! a [`FunctionModule`] of its own, which records what it adds. The object
//! module then takes the results in the order of the functions, which makes
//! the object independent of scheduling.

use std::cell::RefCell;

use cranelift_codegen::ir::{self, FuncRef, GlobalValue, Signature};
use cranelift_codegen::isa::{TargetFrontendConfig, TargetIsa};
use cranelift_codegen::Context;
use cranelift_module::{
    DataDescription, DataId, FuncId, FuncOrDataId, Linkage, Module, ModuleDeclarations,
    ModuleReloc, ModuleRelocTarget,
};
use cranelift_object::ObjectModule;

use super::{
    backend_failure, callable_record, callable_symbol, function_in, malformed_mir, shared_data,
    verify,
};
use crate::backend::BackendError;
use crate::collections::HashMap;
use crate::mir;

/// The namespaces Cranelift gives a module's functions and data in relocations.
pub(super) const FUNCTIONS: u32 = 0;
pub(super) const DATA: u32 = 1;

/// The module as one function sees it: what the object module declared before
/// any function was lowered, and what this function adds. Added items take the
/// numbers after the shared ones until the object module gives them their own.
pub(super) struct FunctionModule<'a> {
    shared: Shared<'a>,
    added: RefCell<Added>,
}

#[derive(Clone, Copy)]
pub(super) struct Shared<'a> {
    isa: &'a dyn TargetIsa,
    pub(super) declarations: &'a ModuleDeclarations,
    pub(super) functions: usize,
    pub(super) data: usize,
}

impl<'a> Shared<'a> {
    fn new(isa: &'a dyn TargetIsa, module: &'a ObjectModule) -> Self {
        let declarations = module.declarations();
        Self {
            isa,
            declarations,
            functions: declarations.get_functions().count(),
            data: declarations.get_data_objects().count(),
        }
    }
}

#[derive(Default)]
#[cfg_attr(test, derive(Debug))]
pub(super) struct Added {
    names: HashMap<String, FuncOrDataId>,
    pub(super) functions: Vec<AddedFunction>,
    pub(super) data: Vec<AddedData>,
}

impl Added {
    pub(super) fn new(functions: Vec<AddedFunction>, data: Vec<AddedData>) -> Self {
        Self {
            names: HashMap::default(),
            functions,
            data,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(Debug))]
pub(super) struct AddedFunction {
    name: String,
    linkage: Linkage,
    signature: Signature,
    /// Declarations of one C function may disagree about its signature.
    foreign: bool,
}

#[cfg_attr(test, derive(Debug))]
pub(super) struct AddedData {
    /// Data that only this function refers to has no name of its own.
    pub(super) name: Option<String>,
    pub(super) linkage: Linkage,
    pub(super) contents: Contents,
}

#[cfg_attr(test, derive(Debug))]
pub(super) enum Contents {
    /// Another object defines it.
    Imported { writable: bool },
    Bytes {
        bytes: Box<[u8]>,
        alignment: Option<u64>,
    },
    /// The record that diagnostic frames of the function refer to.
    Callable(mir::FunctionId),
}

impl<'a> FunctionModule<'a> {
    #[cfg(test)]
    pub(super) fn new(isa: &'a dyn TargetIsa, module: &'a ObjectModule) -> Self {
        Self::over(Shared::new(isa, module))
    }

    #[cfg(test)]
    pub(super) fn into_added(self) -> Added {
        let mut added = self.added.into_inner();
        added.names.clear();
        added
    }

    fn over(shared: Shared<'a>) -> Self {
        Self {
            shared,
            added: RefCell::default(),
        }
    }

    pub(super) fn isa(&self) -> &'a dyn TargetIsa {
        self.shared.isa
    }

    pub(super) fn target_config(&self) -> TargetFrontendConfig {
        self.shared.isa.frontend_config()
    }

    pub(super) fn make_signature(&self) -> Signature {
        Signature::new(self.shared.isa.default_call_conv())
    }

    pub(super) fn make_context(&self) -> Context {
        let mut context = Context::new();
        context.func.signature = self.make_signature();
        context
    }

    pub(super) fn get_name(&self, name: &str) -> Option<FuncOrDataId> {
        (self.shared.declarations.get_name(name))
            .or_else(|| self.added.borrow().names.get(name).copied())
    }

    fn function(&self, id: FuncId) -> (Linkage, Signature) {
        match (id.as_u32() as usize).checked_sub(self.shared.functions) {
            Some(index) => {
                let function = &self.added.borrow().functions[index];
                (function.linkage, function.signature.clone())
            }
            None => {
                let function = self.shared.declarations.get_function_decl(id);
                (function.linkage, function.signature.clone())
            }
        }
    }

    pub(super) fn signature_of(&self, id: FuncId) -> Signature {
        self.function(id).1
    }

    pub(super) fn declare_function(
        &self,
        name: &str,
        linkage: Linkage,
        signature: &Signature,
    ) -> Result<FuncId, BackendError> {
        self.add_function(name, linkage, signature, false)
    }

    /// Declares the C function `name` of another object.
    pub(super) fn declare_foreign(
        &self,
        name: &str,
        signature: &Signature,
    ) -> Result<FuncId, BackendError> {
        self.add_function(name, Linkage::Import, signature, true)
    }

    fn add_function(
        &self,
        name: &str,
        linkage: Linkage,
        signature: &Signature,
        foreign: bool,
    ) -> Result<FuncId, BackendError> {
        match self.get_name(name) {
            Some(FuncOrDataId::Func(id)) if self.signature_of(id) == *signature => Ok(id),
            Some(FuncOrDataId::Func(_)) => {
                Err(backend_failure(format!("{name} has two signatures")))
            }
            Some(FuncOrDataId::Data(_)) => Err(names_both(name)),
            None => {
                let mut added = self.added.borrow_mut();
                let id = FuncId::from_u32((self.shared.functions + added.functions.len()) as u32);
                added.functions.push(AddedFunction {
                    name: name.to_owned(),
                    linkage,
                    signature: signature.clone(),
                    foreign,
                });
                (added.names).insert(name.to_owned(), FuncOrDataId::Func(id));
                Ok(id)
            }
        }
    }

    /// The data `name`, which `contents` describes on its first use. A name
    /// identifies its contents.
    fn add_data(
        &self,
        name: &str,
        linkage: Linkage,
        contents: impl FnOnce() -> Contents,
    ) -> Result<DataId, BackendError> {
        match self.get_name(name) {
            Some(FuncOrDataId::Data(id)) => Ok(id),
            Some(FuncOrDataId::Func(_)) => Err(names_both(name)),
            None => {
                let mut added = self.added.borrow_mut();
                let id = self.push_data(&mut added, Some(name.to_owned()), linkage, contents());
                (added.names).insert(name.to_owned(), FuncOrDataId::Data(id));
                Ok(id)
            }
        }
    }

    fn push_data(
        &self,
        added: &mut Added,
        name: Option<String>,
        linkage: Linkage,
        contents: Contents,
    ) -> DataId {
        added.data.push(AddedData {
            name,
            linkage,
            contents,
        });
        DataId::from_u32((self.shared.data + added.data.len() - 1) as u32)
    }

    /// Data that only this function refers to.
    pub(super) fn own_data(&self, bytes: &[u8], alignment: Option<u64>) -> DataId {
        let bytes = bytes.into();
        let contents = Contents::Bytes { bytes, alignment };
        self.push_data(&mut self.added.borrow_mut(), None, Linkage::Local, contents)
    }

    pub(super) fn import_data(&self, name: &str, writable: bool) -> Result<DataId, BackendError> {
        self.add_data(name, Linkage::Import, || Contents::Imported { writable })
    }

    pub(super) fn named_data(
        &self,
        name: &str,
        bytes: &[u8],
        alignment: Option<u64>,
    ) -> Result<DataId, BackendError> {
        self.add_data(name, Linkage::Local, || Contents::Bytes {
            bytes: bytes.into(),
            alignment,
        })
    }

    /// The record that diagnostic frames of `function` refer to.
    pub(super) fn callable_record(&self, function: &mir::Function) -> Result<DataId, BackendError> {
        self.add_data(&callable_symbol(function.id), Linkage::Local, || {
            Contents::Callable(function.id)
        })
    }

    pub(super) fn declare_func_in_func(&self, id: FuncId, func: &mut ir::Function) -> FuncRef {
        let (linkage, signature) = self.function(id);
        let signature = func.import_signature(signature);
        let name = func.declare_imported_user_function(ir::UserExternalName {
            namespace: FUNCTIONS,
            index: id.as_u32(),
        });
        func.import_function(ir::ExtFuncData {
            name: ir::ExternalName::user(name),
            signature,
            colocated: linkage.is_final(),
            patchable: false,
        })
    }

    pub(super) fn declare_data_in_func(&self, id: DataId, func: &mut ir::Function) -> GlobalValue {
        let linkage = match (id.as_u32() as usize).checked_sub(self.shared.data) {
            Some(index) => self.added.borrow().data[index].linkage,
            None => self.shared.declarations.get_data_decl(id).linkage,
        };
        let name = func.declare_imported_user_function(ir::UserExternalName {
            namespace: DATA,
            index: id.as_u32(),
        });
        func.create_global_value(ir::GlobalValueData::Symbol {
            name: ir::ExternalName::user(name),
            offset: ir::immediates::Imm64::new(0),
            colocated: linkage.is_final(),
            tls: false,
        })
    }
}

fn names_both(name: &str) -> BackendError {
    malformed_mir(format!("{name} names both a function and data"))
}

/// Machine code and what it added to the module it was compiled against.
pub(super) struct CompiledFunction {
    pub(super) id: FuncId,
    pub(super) alignment: u64,
    pub(super) bytes: Vec<u8>,
    pub(super) relocations: Vec<ModuleReloc>,
    pub(super) added: Added,
}

/// Lowers and compiles each of `bodies`, and defines them in `module` in
/// their order. A body whose code `saved` holds is only defined.
pub(super) fn compile_functions<B: Sync>(
    module: &mut ObjectModule,
    isa: &dyn TargetIsa,
    program: &mir::Program,
    bodies: &[B],
    saved: Option<&impl SavedBodies<B>>,
    lower: impl Fn(&FunctionModule<'_>, &B) -> Result<(FuncId, Context), BackendError> + Sync,
) -> Result<(), BackendError> {
    let shared = Shared::new(isa, module);
    let mut workers = vec![(); crate::parallel::worker_count(bodies.len())];
    let compile_body = |index: usize| -> Result<CompiledFunction, BackendError> {
        let body = &bodies[index];
        let saved = saved.and_then(|saved| Some((saved, saved.key(body)?)));
        if let Some((saved, key)) = &saved {
            if let Some(function) = saved.find(key, shared) {
                return Ok(function);
            }
        }
        let functions = FunctionModule::over(shared);
        let (id, context) = lower(&functions, body)?;
        let function = compile(id, context, functions.added.into_inner(), isa)?;
        if let Some((saved, key)) = &saved {
            saved.save(key, &function, shared);
        }
        Ok(function)
    };
    let compiled =
        crate::parallel::map_with(&mut workers, bodies.len(), |(), index| compile_body(index));
    let (functions, data) = (shared.functions, shared.data);
    for function in compiled {
        define(module, program, function?, functions, data)?;
    }
    Ok(())
}

/// The code of earlier builds.
pub(super) trait SavedBodies<B>: Sync {
    type Key;

    /// What `body` is saved under, unless it is always compiled.
    fn key(&self, body: &B) -> Option<Self::Key>;

    fn find(&self, key: &Self::Key, shared: Shared<'_>) -> Option<CompiledFunction>;

    fn save(&self, key: &Self::Key, function: &CompiledFunction, shared: Shared<'_>);
}

/// For bodies that every build compiles.
pub(super) const NOT_SAVED: Option<&NotSaved> = None;

pub(super) enum NotSaved {}

impl<B> SavedBodies<B> for NotSaved {
    type Key = std::convert::Infallible;

    fn key(&self, _: &B) -> Option<Self::Key> {
        match *self {}
    }

    fn find(&self, _: &Self::Key, _: Shared<'_>) -> Option<CompiledFunction> {
        match *self {}
    }

    fn save(&self, _: &Self::Key, _: &CompiledFunction, _: Shared<'_>) {
        match *self {}
    }
}

fn compile(
    id: FuncId,
    mut context: Context,
    added: Added,
    isa: &dyn TargetIsa,
) -> Result<CompiledFunction, BackendError> {
    verify(&context, isa)?;
    context
        .compile(isa, &mut Default::default())
        .map_err(|error| backend_failure(format!("{:?}", error.inner)))?;
    let code = context
        .compiled_code()
        .ok_or_else(|| backend_failure("Cranelift returned no code"))?;
    Ok(CompiledFunction {
        id,
        alignment: u64::from(code.buffer.alignment),
        bytes: code.buffer.data().to_vec(),
        relocations: code
            .buffer
            .relocs()
            .iter()
            .map(|relocation| ModuleReloc::from_mach_reloc(relocation, &context.func, id))
            .collect(),
        added,
    })
}

/// Defines `function`, which was compiled when `module` had declared
/// `shared_functions` functions and `shared_data` data objects.
fn define(
    module: &mut ObjectModule,
    program: &mir::Program,
    mut function: CompiledFunction,
    shared_functions: usize,
    shared_data: usize,
) -> Result<(), BackendError> {
    let functions = (function.added.functions.iter())
        .map(|added| declare_function(module, added))
        .collect::<Result<Vec<_>, _>>()?;
    let owner = function.id.as_u32();
    let data = (function.added.data.iter().enumerate())
        .map(|(index, added)| {
            define_data(module, program, added, || {
                format!("__doria_data_{owner}_{index}")
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    for relocation in &mut function.relocations {
        let ModuleRelocTarget::User { namespace, index } = &mut relocation.name else {
            continue;
        };
        let (shared, added) = match *namespace {
            FUNCTIONS => (shared_functions, &functions),
            _ => (shared_data, &data),
        };
        if let Some(added_index) = (*index as usize).checked_sub(shared) {
            *index = added[added_index];
        }
    }
    module
        .define_function_bytes(
            function.id,
            function.alignment,
            &function.bytes,
            &function.relocations,
        )
        .map_err(|error| backend_failure(format!("{error:?}")))
}

/// The number `module` gives an added function.
fn declare_function(module: &mut ObjectModule, added: &AddedFunction) -> Result<u32, BackendError> {
    if added.foreign {
        if let Some(FuncOrDataId::Func(id)) = module.get_name(&added.name) {
            return Ok(id.as_u32());
        }
    }
    module
        .declare_function(&added.name, added.linkage, &added.signature)
        .map(FuncId::as_u32)
        .map_err(|error| backend_failure(error.to_string()))
}

/// The number `module` gives an added data object, which it defines unless
/// another function already added it.
fn define_data(
    module: &mut ObjectModule,
    program: &mir::Program,
    added: &AddedData,
    own_name: impl FnOnce() -> String,
) -> Result<u32, BackendError> {
    let name = added.name.clone().unwrap_or_else(own_name);
    let id = match &added.contents {
        Contents::Callable(function) => {
            callable_record(module, program, function_in(program, *function)?)?
        }
        Contents::Imported { writable } => module
            .declare_data(&name, added.linkage, *writable, false)
            .map_err(|error| backend_failure(error.to_string()))?,
        Contents::Bytes { bytes, alignment } => {
            let mut description = DataDescription::new();
            description.align = *alignment;
            description.define(bytes.clone());
            shared_data(module, &name, &description)?
        }
    };
    Ok(id.as_u32())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::ir::{types, AbiParam, InstBuilder};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

    /// A function that takes an `i64` and says it returns `returned`.
    fn identity(returned: types::Type) -> Context {
        let mut context = Context::new();
        let signature = &mut context.func.signature;
        signature.params.push(AbiParam::new(types::I64));
        signature.returns.push(AbiParam::new(returned));
        let mut builder_context = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_all_blocks();
        let value = builder.block_params(entry)[0];
        builder.ins().return_(&[value]);
        context
    }

    #[test]
    fn a_malformed_function_is_refused_before_it_is_compiled() {
        let isa = cranelift_native::builder()
            .unwrap()
            .finish(super::super::native_flags().unwrap())
            .unwrap();
        let compile = |returned| {
            compile(
                FuncId::from_u32(0),
                identity(returned),
                Added::default(),
                &*isa,
            )
        };

        assert!(!compile(types::I64).unwrap().bytes.is_empty());
        let refused = compile(types::F64).err().expect("the types disagree");
        assert!(format!("{refused:?}").contains("Cranelift verification failed"));
    }

    /// Compiles two functions that each call `name`, with one argument of each
    /// type, and returns the module they are defined in.
    fn callers(
        types: [types::Type; 2],
        declare: impl Fn(&FunctionModule<'_>, &Signature) -> Result<FuncId, BackendError> + Sync,
    ) -> Result<ObjectModule, BackendError> {
        let isa = cranelift_native::builder()
            .unwrap()
            .finish(super::super::native_flags().unwrap())
            .unwrap();
        let mut module = ObjectModule::new(
            cranelift_object::ObjectBuilder::new(
                isa.clone(),
                "callers",
                cranelift_module::default_libcall_names(),
            )
            .unwrap(),
        );
        let program = crate::lower_source_to_mir("callers.doria", "function main(): void {}");
        let bodies = types.map(|ty| {
            let mut signature = module.make_signature();
            signature.params.push(AbiParam::new(ty));
            let name = format!("caller_{ty}");
            let id = module.declare_function(&name, Linkage::Local, &signature);
            (id.unwrap(), signature)
        });
        compile_functions(
            &mut module,
            &*isa,
            &program.unwrap(),
            &bodies,
            NOT_SAVED,
            |module, (id, signature)| {
                let mut context = module.make_context();
                context.func.signature = signature.clone();
                let mut builder_context = FunctionBuilderContext::new();
                let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
                let entry = builder.create_block();
                builder.append_block_params_for_function_params(entry);
                builder.switch_to_block(entry);
                builder.seal_all_blocks();
                let callee = declare(module, signature)?;
                let callee = module.declare_func_in_func(callee, builder.func);
                let argument = builder.block_params(entry)[0];
                builder.ins().call(callee, &[argument]);
                builder.ins().return_(&[]);
                Ok((*id, context))
            },
        )?;
        Ok(module)
    }

    #[test]
    fn only_a_c_function_may_be_declared_with_two_signatures() {
        let imports = |module: &ObjectModule| {
            let functions = module.declarations().get_functions();
            functions
                .filter(|(_, function)| function.linkage == Linkage::Import)
                .count()
        };
        let both = [types::I64, types::F64];
        let foreign = callers(both, |module, signature| {
            module.declare_foreign("puts", signature)
        });
        assert_eq!(imports(&foreign.unwrap()), 1);

        let runtime = |module: &FunctionModule<'_>, signature: &Signature| {
            module.declare_function("dr_test", Linkage::Import, signature)
        };
        assert!(callers(both, runtime).is_err());
    }
}
