//! Lets LLVM choose how a function that several units call takes its arguments.
//!
//! LLVM passes the words behind a pointer in place of the pointer, and leaves
//! out arguments that nothing reads, but only where it sees every call. Such a
//! function is therefore split in two while its unit is optimized: a body
//! that is private to the unit, and an entry with the declared signature,
//! which other units see and which does nothing but call the body. Where LLVM
//! changed what the body receives, both are shared, and every caller takes in
//! the entry and calls the body itself. Otherwise the body becomes the
//! function again.

use inkwell::attributes::{Attribute, AttributeLoc};
use inkwell::context::Context;
use inkwell::llvm_sys::core::{
    LLVMGetCalledValue, LLVMGetNumOperands, LLVMGetOperand, LLVMIsACallInst, LLVMIsAReturnInst,
};
use inkwell::module::{Linkage, Module};
use inkwell::values::{AsValueRef, BasicMetadataValueEnum, CallSiteValue, FunctionValue};

use super::super::build;
use super::super::machine_code::for_each_call;
use super::define_for_others;
use crate::backend::BackendError;

/// Follows the name of a function in the name of its body.
const BODY: &str = ".body";

pub(super) struct Entry {
    name: String,
    convention: u32,
}

/// The function whose body or entry `symbol` names.
pub(super) fn function_name(symbol: &str) -> &str {
    symbol.strip_suffix(BODY).unwrap_or(symbol)
}

/// Puts an entry before `function`, which other units only call.
pub(super) fn split<'ctx>(
    context: &'ctx Context,
    module: &Module<'ctx>,
    function: FunctionValue<'ctx>,
) -> Result<Entry, BackendError> {
    let name = function.get_name().to_string_lossy().into_owned();
    let convention = function.get_call_conventions();
    function
        .as_global_value()
        .set_name(&format!("{name}{BODY}"));
    function.set_linkage(Linkage::Internal);
    let entry = module.add_function(&name, function.get_type(), Some(Linkage::External));
    entry.set_call_conventions(convention);
    let builder = context.create_builder();
    builder.position_at_end(context.append_basic_block(entry, "entry"));
    let arguments = entry.get_param_iter().map(BasicMetadataValueEnum::from);
    let call = build(builder.build_call(function, &arguments.collect::<Vec<_>>(), ""))?;
    call.set_call_convention(convention);
    call.add_attribute(AttributeLoc::Function, noinline(context));
    build(match call.try_as_basic_value().basic() {
        Some(result) => builder.build_return(Some(&result)),
        None => builder.build_return(None),
    })?;
    Ok(Entry { name, convention })
}

/// Whether `entry` still gives `body` its own arguments, and its caller the
/// result. The types alone do not tell: a pointer may have been replaced by
/// the pointer it leads to.
fn passes_everything_on(entry: FunctionValue<'_>, body: FunctionValue<'_>) -> bool {
    if entry.get_type() != body.get_type() || entry.count_basic_blocks() != 1 {
        return false;
    }
    let block = entry.get_first_basic_block();
    let instructions = block.map(|block| block.get_instructions().collect::<Vec<_>>());
    let Some([call, end]) = instructions.as_deref() else {
        return false;
    };
    let arguments = entry
        .get_param_iter()
        .map(|argument| argument.as_value_ref());
    // SAFETY: `call`, `end` and `body` belong to one live module, and every
    // operand read is within the count LLVM gives.
    unsafe {
        let [call, end] = [call.as_value_ref(), end.as_value_ref()];
        !LLVMIsACallInst(call).is_null()
            && LLVMGetCalledValue(call) == body.as_value_ref()
            && (0..)
                .zip(arguments)
                .all(|(at, argument)| LLVMGetOperand(call, at) == argument)
            && !LLVMIsAReturnInst(end).is_null()
            && (LLVMGetNumOperands(end) == 0 || LLVMGetOperand(end, 0) == call)
    }
}

fn noinline(context: &Context) -> Attribute {
    context.create_enum_attribute(Attribute::get_named_enum_kind_id("noinline"), 0)
}

impl Entry {
    /// Shares the function, now that LLVM has simplified `module`.
    pub(super) fn share<'ctx>(self, context: &'ctx Context, module: &Module<'ctx>) {
        let body = module.get_function(&format!("{}{BODY}", self.name));
        let entry = module.get_function(&self.name);
        let (Some(body), Some(entry)) = (body, entry) else {
            // The result was plain enough for the entry to hold it.
            if let Some(entry) = entry {
                define_for_others(module, entry.as_global_value(), ".text");
            }
            return;
        };
        if passes_everything_on(entry, body) {
            // SAFETY: nothing in the unit uses the entry.
            unsafe { entry.delete() };
            body.as_global_value().set_name(&self.name);
            body.set_call_conventions(self.convention);
            for_each_call(body.as_value_ref(), &mut |call: CallSiteValue<'ctx>| {
                call.set_call_convention(self.convention);
            });
        } else {
            let kind = Attribute::get_named_enum_kind_id("noinline");
            for_each_call(body.as_value_ref(), &mut |call: CallSiteValue<'ctx>| {
                call.remove_enum_attribute(AttributeLoc::Function, kind);
            });
            let always = Attribute::get_named_enum_kind_id("alwaysinline");
            let always = context.create_enum_attribute(always, 0);
            entry.add_attribute(AttributeLoc::Function, always);
            define_for_others(module, entry.as_global_value(), ".text");
        }
        define_for_others(module, body.as_global_value(), ".text");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen_llvm::{empty_module, host_target_machine, simplify_module};
    use inkwell::{AddressSpace, IntPredicate};

    enum Work {
        /// Takes a word, and reads it.
        Word,
        /// Takes a pointer to a word and a word that nothing reads.
        WordBehindPointer,
        /// Takes a pointer to a pointer to a word.
        PointerBehindPointer,
    }

    /// The simplified unit of a function that is long enough to stay one.
    fn simplified(work: Work) -> String {
        let machine = host_target_machine().unwrap();
        let context = Context::create();
        let module = empty_module(&context, &machine, None);
        let word = context.i64_type();
        let pointer = context.ptr_type(AddressSpace::default());
        let ty = match work {
            Work::Word => word.fn_type(&[word.into()], false),
            Work::WordBehindPointer => word.fn_type(&[pointer.into(), word.into()], false),
            Work::PointerBehindPointer => word.fn_type(&[pointer.into()], false),
        };
        let function = module.add_function("work", ty, None);
        let step = module.add_function("step", word.fn_type(&[word.into()], false), None);
        let look = module.add_function("look", word.fn_type(&[pointer.into()], false), None);
        let builder = context.create_builder();
        let [start, first, second] =
            ["start", "first", "second"].map(|name| context.append_basic_block(function, name));
        builder.position_at_end(start);
        let given = function.get_first_param().unwrap();
        let value = match work {
            Work::Word => given,
            Work::WordBehindPointer => {
                (builder.build_load(word, given.into_pointer_value(), "")).unwrap()
            }
            Work::PointerBehindPointer => {
                let inner = builder.build_load(pointer, given.into_pointer_value(), "");
                let look = builder.build_call(look, &[inner.unwrap().into()], "");
                look.unwrap().try_as_basic_value().unwrap_basic()
            }
        }
        .into_int_value();
        let small = builder
            .build_int_compare(IntPredicate::ULT, value, word.const_int(9, false), "")
            .unwrap();
        (builder.build_conditional_branch(small, first, second)).unwrap();
        for block in [first, second] {
            builder.position_at_end(block);
            let result = builder.build_call(step, &[value.into()], "").unwrap();
            let result = result.try_as_basic_value().unwrap_basic();
            builder.build_return(Some(&result)).unwrap();
        }
        let entry = split(&context, &module, function).unwrap();
        module.verify().unwrap();
        simplify_module(&module, &machine).unwrap();
        entry.share(&context, &module);
        module.verify().unwrap();
        module.print_to_string().to_string()
    }

    #[test]
    fn a_body_with_another_signature_has_an_entry() {
        let ir = simplified(Work::WordBehindPointer);
        assert!(ir.contains("define hidden"), "{ir}");
        assert!(ir.contains("i64 @work(ptr"), "{ir}");
        assert!(ir.contains("i64 @work.body(i64"), "{ir}");
        assert!(ir.contains("alwaysinline"), "{ir}");
        assert!(!ir.contains("noinline"), "{ir}");
    }

    #[test]
    fn a_pointer_replaced_by_the_pointer_it_leads_to_has_an_entry() {
        let ir = simplified(Work::PointerBehindPointer);
        assert!(ir.contains("i64 @work(ptr"), "{ir}");
        assert!(ir.contains("i64 @work.body(ptr"), "{ir}");
        assert!(ir.contains("load ptr"), "{ir}");
    }

    #[test]
    fn a_function_that_keeps_its_signature_has_none() {
        let ir = simplified(Work::Word);
        assert!(ir.contains("i64 @work(i64"), "{ir}");
        assert!(!ir.contains(".body") && !ir.contains("fastcc"), "{ir}");
    }
}
