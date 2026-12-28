//! Values and blocks of a module, as small copyable handles.
//!
//! `inkwell` ties a value to its type, while a pass that copies code treats
//! every instruction alike. The handles here call LLVM's C interface.
//!
//! Every handle comes from the module the pass was given. The module outlives
//! the pass, and a handle is dropped before the pass deletes what it names.
//! That is what makes the calls below sound.

use std::ffi::CStr;

use inkwell::llvm_sys::core::*;
use inkwell::llvm_sys::prelude::{
    LLVMBasicBlockRef, LLVMBuilderRef, LLVMContextRef, LLVMModuleRef, LLVMTypeRef, LLVMUseRef,
    LLVMValueRef,
};
use inkwell::llvm_sys::{LLVMAtomicOrdering, LLVMTypeKind};
pub(super) use inkwell::llvm_sys::{LLVMIntPredicate as Predicate, LLVMOpcode as Opcode};
use inkwell::module::Module;

const UNNAMED: *const std::ffi::c_char = c"".as_ptr();

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct Value(LLVMValueRef);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct Block(LLVMBasicBlockRef);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct Type(LLVMTypeRef);

/// An operation whose result comes with a bit that says it did not fit.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct Checked {
    pub operation: Operation,
    pub signed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Operation {
    Add,
    Sub,
    Mul,
}

impl Type {
    /// The width of an integer type.
    pub(super) fn bits(self) -> Option<u32> {
        unsafe {
            (LLVMGetTypeKind(self.0) == LLVMTypeKind::LLVMIntegerTypeKind)
                .then(|| LLVMGetIntTypeWidth(self.0))
        }
    }

    pub(super) fn constant(self, value: i64) -> Value {
        Value(unsafe { LLVMConstInt(self.0, value as u64, 1) })
    }
}

impl Value {
    pub(super) fn ty(self) -> Type {
        Type(unsafe { LLVMTypeOf(self.0) })
    }

    /// The block of an instruction; `None` for every other value.
    pub(super) fn block(self) -> Option<Block> {
        unsafe {
            (!LLVMIsAInstruction(self.0).is_null()).then(|| Block(LLVMGetInstructionParent(self.0)))
        }
    }

    pub(super) fn opcode(self) -> Opcode {
        unsafe { LLVMGetInstructionOpcode(self.0) }
    }

    pub(super) fn operand(self, index: u32) -> Value {
        Value(unsafe { LLVMGetOperand(self.0, index) })
    }

    pub(super) fn operand_count(self) -> u32 {
        unsafe { LLVMGetNumOperands(self.0) as u32 }
    }

    pub(super) fn operands(self) -> impl Iterator<Item = Value> {
        (0..self.operand_count()).map(move |index| self.operand(index))
    }

    pub(super) fn set_operand(self, index: u32, value: Value) {
        unsafe { LLVMSetOperand(self.0, index, value.0) }
    }

    /// An integer constant of at most 64 bits, read as signed.
    pub(super) fn constant(self) -> Option<i64> {
        unsafe {
            let known = !LLVMIsAConstantInt(self.0).is_null()
                && self.ty().bits().is_some_and(|bits| bits <= 64);
            known.then(|| LLVMConstIntGetSExtValue(self.0))
        }
    }

    pub(super) fn predicate(self) -> Predicate {
        unsafe { LLVMGetICmpPredicate(self.0) }
    }

    /// Whether an `or` joins bits that are never both set, which adds them.
    pub(super) fn is_disjoint(self) -> bool {
        unsafe { LLVMGetIsDisjoint(self.0) != 0 }
    }

    /// The one index of an `extractvalue`.
    pub(super) fn extracted_index(self) -> Option<u32> {
        unsafe { (LLVMGetNumIndices(self.0) == 1).then(|| *LLVMGetIndices(self.0)) }
    }

    /// Whether a load or store is an ordinary one.
    pub(super) fn is_plain_access(self) -> bool {
        unsafe {
            LLVMGetVolatile(self.0) == 0
                && LLVMGetOrdering(self.0) == LLVMAtomicOrdering::LLVMAtomicOrderingNotAtomic
        }
    }

    pub(super) fn is_alloca(self) -> bool {
        unsafe { !LLVMIsAAllocaInst(self.0).is_null() }
    }

    /// The name of the intrinsic a call runs, without the types it is for.
    pub(super) fn intrinsic(self) -> Option<&'static str> {
        unsafe {
            if self.opcode() != Opcode::LLVMCall {
                return None;
            }
            let callee = LLVMGetCalledValue(self.0);
            if LLVMIsAFunction(callee).is_null() || LLVMGetIntrinsicID(callee) == 0 {
                return None;
            }
            let mut length = 0;
            // The module owns the name, and the pass deletes no function.
            let name = LLVMGetValueName2(callee, &mut length);
            let mut name =
                std::str::from_utf8(std::slice::from_raw_parts(name.cast(), length)).ok()?;
            while let Some((rest, last)) = name.rsplit_once('.') {
                let is_type = last.starts_with(['i', 'f', 'p', 'v'])
                    && last.ends_with(|end: char| end.is_ascii_digit());
                if !is_type {
                    break;
                }
                name = rest;
            }
            Some(name)
        }
    }

    /// The operation of a call that reports whether its result fits.
    pub(super) fn checked(self) -> Option<Checked> {
        let (operation, signed) = match self.intrinsic()? {
            "llvm.sadd.with.overflow" => (Operation::Add, true),
            "llvm.uadd.with.overflow" => (Operation::Add, false),
            "llvm.ssub.with.overflow" => (Operation::Sub, true),
            "llvm.usub.with.overflow" => (Operation::Sub, false),
            "llvm.smul.with.overflow" => (Operation::Mul, true),
            "llvm.umul.with.overflow" => (Operation::Mul, false),
            _ => return None,
        };
        Some(Checked { operation, signed })
    }

    /// The name of the memory class a load or store is marked with.
    pub(super) fn memory_class(self, kind: u32) -> Option<&'static [u8]> {
        unsafe {
            let access = LLVMGetMetadata(self.0, kind);
            let node = metadata_operand(access)?;
            let name = metadata_operand(node)?;
            let mut length = 0;
            let text = LLVMGetMDString(name, &mut length);
            // The context owns the text, and it outlives the pass.
            (!text.is_null()).then(|| std::slice::from_raw_parts(text.cast(), length as usize))
        }
    }

    pub(super) fn next(self) -> Option<Value> {
        let next = unsafe { LLVMGetNextInstruction(self.0) };
        (!next.is_null()).then_some(Value(next))
    }

    /// The instructions that use this value.
    pub(super) fn users(self) -> Vec<Value> {
        let mut users = Vec::new();
        unsafe {
            let mut current: LLVMUseRef = LLVMGetFirstUse(self.0);
            while !current.is_null() {
                users.push(Value(LLVMGetUser(current)));
                current = LLVMGetNextUse(current);
            }
        }
        users
    }

    pub(super) fn is_used(self) -> bool {
        unsafe { !LLVMGetFirstUse(self.0).is_null() }
    }

    pub(super) fn is_phi(self) -> bool {
        self.block().is_some() && self.opcode() == Opcode::LLVMPHI
    }

    pub(super) fn incoming(self) -> Vec<(Value, Block)> {
        unsafe {
            (0..LLVMCountIncoming(self.0))
                .map(|index| {
                    (
                        Value(LLVMGetIncomingValue(self.0, index)),
                        Block(LLVMGetIncomingBlock(self.0, index)),
                    )
                })
                .collect()
        }
    }

    pub(super) fn incoming_from(self, block: Block) -> Option<Value> {
        self.incoming()
            .into_iter()
            .find_map(|(value, from)| (from == block).then_some(value))
    }

    pub(super) fn add_incoming(self, value: Value, block: Block) {
        unsafe { LLVMAddIncoming(self.0, [value.0].as_mut_ptr(), [block.0].as_mut_ptr(), 1) }
    }

    pub(super) fn replace_uses_with(self, value: Value) {
        unsafe { LLVMReplaceAllUsesWith(self.0, value.0) }
    }

    pub(super) fn erase(self) {
        unsafe { LLVMInstructionEraseFromParent(self.0) }
    }

    /// Takes back the promises that make a result poison when they are broken.
    /// A copy that runs where the original might not have must make none.
    fn drop_promises(self) {
        unsafe {
            match self.opcode() {
                Opcode::LLVMAdd | Opcode::LLVMSub | Opcode::LLVMMul | Opcode::LLVMShl => {
                    LLVMSetNSW(self.0, 0);
                    LLVMSetNUW(self.0, 0);
                }
                Opcode::LLVMLShr | Opcode::LLVMAShr => LLVMSetExact(self.0, 0),
                Opcode::LLVMOr => LLVMSetIsDisjoint(self.0, 0),
                Opcode::LLVMZExt => LLVMSetNNeg(self.0, 0),
                Opcode::LLVMGetElementPtr => LLVMSetIsInBounds(self.0, 0),
                _ => {}
            }
        }
    }
}

unsafe fn metadata_operand(node: LLVMValueRef) -> Option<LLVMValueRef> {
    unsafe {
        if node.is_null() || LLVMIsAMDNode(node).is_null() {
            return None;
        }
        let count = LLVMGetMDNodeNumOperands(node) as usize;
        let mut operands = vec![std::ptr::null_mut(); count];
        LLVMGetMDNodeOperands(node, operands.as_mut_ptr());
        operands.first().copied().filter(|first| !first.is_null())
    }
}

impl Block {
    pub(super) fn instructions(self) -> impl Iterator<Item = Value> {
        let first = unsafe { LLVMGetFirstInstruction(self.0) };
        std::iter::successors((!first.is_null()).then_some(Value(first)), |value| {
            value.next()
        })
    }

    pub(super) fn phis(self) -> impl Iterator<Item = Value> {
        self.instructions().take_while(|value| value.is_phi())
    }

    /// The instructions that lead to this block, and the phis that name it.
    pub(super) fn users(self) -> Vec<Value> {
        Value(unsafe { LLVMBasicBlockAsValue(self.0) }).users()
    }

    pub(super) fn terminator(self) -> Value {
        Value(unsafe { LLVMGetBasicBlockTerminator(self.0) })
    }

    pub(super) fn successors(self) -> Vec<Block> {
        let end = self.terminator();
        unsafe {
            (0..LLVMGetNumSuccessors(end.0))
                .map(|index| Block(LLVMGetSuccessor(end.0, index)))
                .collect()
        }
    }

    /// Makes every edge from this block to `from` lead to `to`.
    pub(super) fn redirect(self, from: Block, to: Block) {
        let end = self.terminator();
        for (index, successor) in self.successors().into_iter().enumerate() {
            if successor == from {
                unsafe { LLVMSetSuccessor(end.0, index as u32, to.0) }
            }
        }
    }

    /// Whether the block ends the program or the thread.
    pub(super) fn never_returns(self) -> bool {
        self.terminator().opcode() == Opcode::LLVMUnreachable
    }

    pub(super) fn delete(self) {
        unsafe { LLVMDeleteBasicBlock(self.0) }
    }
}

/// Writes instructions at the end of a block.
pub(super) struct Writer {
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    pub memory_class_kind: u32,
}

impl Drop for Writer {
    fn drop(&mut self) {
        unsafe { LLVMDisposeBuilder(self.builder) }
    }
}

impl Writer {
    pub(super) fn new(module: &Module<'_>) -> Self {
        let module = module.as_mut_ptr();
        unsafe {
            let context = LLVMGetModuleContext(module);
            Self {
                context,
                module,
                builder: LLVMCreateBuilderInContext(context),
                memory_class_kind: LLVMGetMDKindIDInContext(context, c"tbaa".as_ptr(), 4),
            }
        }
    }

    /// The blocks of every function that has a body, entry first.
    pub(super) fn functions(&self) -> Vec<Vec<Block>> {
        let mut functions = Vec::new();
        unsafe {
            let mut function = LLVMGetFirstFunction(self.module);
            while !function.is_null() {
                let mut blocks = Vec::new();
                let mut block = LLVMGetFirstBasicBlock(function);
                while !block.is_null() {
                    blocks.push(Block(block));
                    block = LLVMGetNextBasicBlock(block);
                }
                if !blocks.is_empty() {
                    functions.push(blocks);
                }
                function = LLVMGetNextFunction(function);
            }
        }
        functions
    }

    pub(super) fn block_before(&self, next: Block, name: &CStr) -> Block {
        Block(unsafe { LLVMInsertBasicBlockInContext(self.context, next.0, name.as_ptr()) })
    }

    pub(super) fn at_end(&self, block: Block) {
        unsafe { LLVMPositionBuilderAtEnd(self.builder, block.0) }
    }

    pub(super) fn before(&self, instruction: Value) {
        unsafe { LLVMPositionBuilderBefore(self.builder, instruction.0) }
    }

    /// Writes a copy of `original`.
    pub(super) fn copy(&self, original: Value) -> Value {
        unsafe {
            let copy = LLVMInstructionClone(original.0);
            LLVMInsertIntoBuilder(self.builder, copy);
            Value(copy)
        }
    }

    /// Writes a copy that may run where `original` would not have.
    pub(super) fn copy_ahead(&self, original: Value) -> Value {
        let copy = self.copy(original);
        copy.drop_promises();
        copy
    }

    pub(super) fn phi(&self, ty: Type) -> Value {
        Value(unsafe { LLVMBuildPhi(self.builder, ty.0, UNNAMED) })
    }

    pub(super) fn jump(&self, to: Block) {
        unsafe { LLVMBuildBr(self.builder, to.0) };
    }

    pub(super) fn branch(&self, condition: Value, then: Block, otherwise: Block) {
        unsafe { LLVMBuildCondBr(self.builder, condition.0, then.0, otherwise.0) };
    }

    pub(super) fn compare(&self, predicate: Predicate, left: Value, right: Value) -> Value {
        Value(unsafe { LLVMBuildICmp(self.builder, predicate, left.0, right.0, UNNAMED) })
    }

    pub(super) fn and(&self, left: Value, right: Value) -> Value {
        Value(unsafe { LLVMBuildAnd(self.builder, left.0, right.0, UNNAMED) })
    }

    pub(super) fn or(&self, left: Value, right: Value) -> Value {
        Value(unsafe { LLVMBuildOr(self.builder, left.0, right.0, UNNAMED) })
    }

    pub(super) fn not(&self, value: Value) -> Value {
        Value(unsafe { LLVMBuildNot(self.builder, value.0, UNNAMED) })
    }

    pub(super) fn freeze(&self, value: Value) -> Value {
        Value(unsafe { LLVMBuildFreeze(self.builder, value.0, UNNAMED) })
    }

    pub(super) fn select(&self, condition: Value, then: Value, otherwise: Value) -> Value {
        Value(unsafe { LLVMBuildSelect(self.builder, condition.0, then.0, otherwise.0, UNNAMED) })
    }

    pub(super) fn arithmetic(&self, operation: Operation, left: Value, right: Value) -> Value {
        Value(unsafe {
            match operation {
                Operation::Add => LLVMBuildAdd(self.builder, left.0, right.0, UNNAMED),
                Operation::Sub => LLVMBuildSub(self.builder, left.0, right.0, UNNAMED),
                Operation::Mul => LLVMBuildMul(self.builder, left.0, right.0, UNNAMED),
            }
        })
    }

    /// Writes an operation whose result is known to fit.
    pub(super) fn exact_arithmetic(&self, checked: Checked, left: Value, right: Value) -> Value {
        let result = self.arithmetic(checked.operation, left, right);
        if result.block().is_some() {
            unsafe {
                if checked.signed {
                    LLVMSetNSW(result.0, 1);
                } else {
                    LLVMSetNUW(result.0, 1);
                }
            }
        }
        result
    }

    /// The result of an operation, and whether it did not fit.
    pub(super) fn checked_arithmetic(
        &self,
        checked: Checked,
        left: Value,
        right: Value,
    ) -> (Value, Value) {
        let name = match (checked.operation, checked.signed) {
            (Operation::Add, true) => "llvm.sadd.with.overflow",
            (Operation::Add, false) => "llvm.uadd.with.overflow",
            (Operation::Sub, true) => "llvm.ssub.with.overflow",
            (Operation::Sub, false) => "llvm.usub.with.overflow",
            (Operation::Mul, true) => "llvm.smul.with.overflow",
            (Operation::Mul, false) => "llvm.umul.with.overflow",
        };
        unsafe {
            let id = LLVMLookupIntrinsicID(name.as_ptr().cast(), name.len());
            let mut types = [left.ty().0];
            let callee = LLVMGetIntrinsicDeclaration(self.module, id, types.as_mut_ptr(), 1);
            let ty = LLVMIntrinsicGetType(self.context, id, types.as_mut_ptr(), 1);
            let mut arguments = [left.0, right.0];
            let pair = LLVMBuildCall2(self.builder, ty, callee, arguments.as_mut_ptr(), 2, UNNAMED);
            (
                Value(LLVMBuildExtractValue(self.builder, pair, 0, UNNAMED)),
                Value(LLVMBuildExtractValue(self.builder, pair, 1, UNNAMED)),
            )
        }
    }

    /// How many bits above the highest set one are zero: all for zero.
    pub(super) fn leading_zeros(&self, value: Value) -> Value {
        let name = "llvm.ctlz";
        unsafe {
            let id = LLVMLookupIntrinsicID(name.as_ptr().cast(), name.len());
            let mut types = [value.ty().0];
            let callee = LLVMGetIntrinsicDeclaration(self.module, id, types.as_mut_ptr(), 1);
            let ty = LLVMIntrinsicGetType(self.context, id, types.as_mut_ptr(), 1);
            let mut arguments = [value.0, self.truth(false).0];
            let call = LLVMBuildCall2(self.builder, ty, callee, arguments.as_mut_ptr(), 2, UNNAMED);
            Value(call)
        }
    }

    pub(super) fn shift_left(&self, value: Value, by: Value) -> Value {
        Value(unsafe { LLVMBuildShl(self.builder, value.0, by.0, UNNAMED) })
    }

    /// Unsigned division and its remainder. The divisor is not zero.
    pub(super) fn divide(&self, left: Value, right: Value) -> (Value, Value) {
        unsafe {
            (
                Value(LLVMBuildUDiv(self.builder, left.0, right.0, UNNAMED)),
                Value(LLVMBuildURem(self.builder, left.0, right.0, UNNAMED)),
            )
        }
    }

    pub(super) fn widen(&self, value: Value, ty: Type, signed: bool) -> Value {
        Value(unsafe {
            if signed {
                LLVMBuildSExt(self.builder, value.0, ty.0, UNNAMED)
            } else {
                LLVMBuildZExt(self.builder, value.0, ty.0, UNNAMED)
            }
        })
    }

    pub(super) fn narrow(&self, value: Value, ty: Type) -> Value {
        Value(unsafe { LLVMBuildTrunc(self.builder, value.0, ty.0, UNNAMED) })
    }

    pub(super) fn truth(&self, value: bool) -> Value {
        Value(unsafe { LLVMConstInt(LLVMInt1TypeInContext(self.context), u64::from(value), 0) })
    }

    /// Writes a load of the value that `store` replaces.
    pub(super) fn load_replaced(&self, store: Value, address: Value) -> Value {
        self.load(store.operand(0).ty(), store, address)
    }

    /// Writes the load `original` from `address`, without what the original
    /// promises about the value.
    pub(super) fn load_ahead(&self, original: Value, address: Value) -> Value {
        self.load(original.ty(), original, address)
    }

    fn load(&self, ty: Type, like: Value, address: Value) -> Value {
        unsafe {
            let load = LLVMBuildLoad2(self.builder, ty.0, address.0, UNNAMED);
            LLVMSetAlignment(load, LLVMGetAlignment(like.0));
            self.mark_like(load, like);
            Value(load)
        }
    }

    pub(super) fn store_like(&self, like: Value, value: Value, address: Value) {
        unsafe {
            let store = LLVMBuildStore(self.builder, value.0, address.0);
            LLVMSetAlignment(store, LLVMGetAlignment(like.0));
            self.mark_like(store, like);
        }
    }

    unsafe fn mark_like(&self, access: LLVMValueRef, like: Value) {
        unsafe {
            let class = LLVMGetMetadata(like.0, self.memory_class_kind);
            if !class.is_null() {
                LLVMSetMetadata(access, self.memory_class_kind, class);
            }
        }
    }
}
