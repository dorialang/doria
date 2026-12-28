//! Reads a borrowed value from the place it is borrowed from.
//!
//! The place may be stored as any type the borrowed view can come from: a
//! class behind an interface view may be a class property, a list element or
//! another interface. Its key says which at run time. A read that names every
//! possible storage in place grows with the classes of the program, and one
//! stands wherever a borrowed value is used, so:
//!
//! - an object without a dynamic descriptor is the first word of every
//!   storage that can hold it, and needs no key;
//! - an object with one, and an interface view, are read by one function for
//!   each type, which finds the storage by its key;
//! - every other type has at most a few storages, read in place.

use super::*;
use cranelift_module::FuncOrDataId;

/// How a view of `target` is read from the storage its key names.
enum Read {
    /// The object, which every storage holds first.
    FirstWord,
    /// A call of the type's reading function.
    ByFunction,
    InPlace,
}

impl Read {
    fn of(program: &mir::Program, target: mir::Type) -> Self {
        match target {
            mir::Type::Class(class) | mir::Type::NullableClass(class) => {
                if class_uses_open_carrier(program, class) {
                    Self::ByFunction
                } else {
                    Self::FirstWord
                }
            }
            mir::Type::Interface(_) | mir::Type::NullableInterface(_) => Self::ByFunction,
            mir::Type::Collection(_) | mir::Type::NullableCollection(_) => Self::FirstWord,
            _ => Self::InPlace,
        }
    }
}

/// Reads the value at `home`, which is a place, into `target_slot`.
pub(super) fn read_into(
    builder: &mut FunctionBuilder,
    home: BorrowHome,
    target: mir::Type,
    target_slot: StackSlot,
    resources: &mut LoweringResources<'_, '_>,
) -> Result<(), BackendError> {
    let pointer = resources.module.target_config().pointer_type();
    match Read::of(resources.program, target) {
        Read::FirstWord => {
            let flags = cranelift_codegen::ir::MachMemFlags::trusted();
            let object = builder.ins().load(pointer, flags, home.address, 0);
            builder.ins().stack_store(pointer, object, target_slot, 0);
            Ok(())
        }
        Read::ByFunction => {
            let reader = declare_reader(resources.module, target)?;
            let reader = resources.module.declare_func_in_func(reader, builder.func);
            let output = builder.ins().stack_addr(pointer, target_slot, 0);
            builder
                .ins()
                .call(reader, &[home.address, home.source_type, output]);
            Ok(())
        }
        Read::InPlace => with_borrow_home_type(
            builder,
            home,
            target,
            resources,
            |builder, source, resources| {
                let value = read_storage(builder, home, source, target, resources)?;
                store_lowered_to_stack(
                    builder,
                    resources.program,
                    target,
                    target_slot,
                    value,
                    pointer,
                )
            },
        ),
    }
}

/// Reads the value at `home` from `source` storage as a `target` value.
fn read_storage(
    builder: &mut FunctionBuilder,
    home: BorrowHome,
    source: native_closure_abi::BorrowHomeStorage,
    target: mir::Type,
    resources: &mut LoweringResources<'_, '_>,
) -> Result<LoweredValue, BackendError> {
    let pointer = resources.module.target_config().pointer_type();
    let value = if source.is_boxed_class() {
        let flags = cranelift_codegen::ir::MachMemFlags::trusted();
        LoweredValue::OpenClass {
            object: builder.ins().load(pointer, flags, home.address, 0),
            descriptor: builder
                .ins()
                .load(pointer, flags, home.address, pointer.bytes() as i32),
        }
    } else {
        load_borrow_home_storage(builder, resources.program, source, home.address, pointer)
    };
    if native_closure_abi::borrow_home_type_key(target) == 0 {
        return Ok(value);
    }
    project_stored_value(
        builder,
        value,
        source,
        native_closure_abi::BorrowHomeStorage::Value(target),
        resources,
    )
}

fn reader_name(target: mir::Type) -> String {
    format!(
        "__doria_read_borrowed_{}",
        native_closure_abi::borrow_home_type_key(target)
    )
}

/// The function that reads a `target` view: the place's address, its key and
/// where the view goes. A nullable view has its type's layout, and its reader.
fn declare_reader(module: &mut ObjectModule, target: mir::Type) -> Result<FuncId, BackendError> {
    let pointer = module.target_config().pointer_type();
    let mut signature = module.make_signature();
    signature.params.extend([AbiParam::new(pointer); 3]);
    module
        .declare_function(&reader_name(target), Linkage::Local, &signature)
        .map_err(|error| backend_failure(error.to_string()))
}

/// Defines the reading functions that the functions lowered so far call.
pub(super) fn define_readers(
    module: &mut ObjectModule,
    compiler: &mut parallel::FunctionCompiler,
    program: &mir::Program,
    declarations: &DeclaredNativeItems<'_>,
) -> Result<(), BackendError> {
    let classes = program
        .classes
        .iter()
        .map(|class| mir::Type::Class(class.id));
    let interfaces = (0..program.interface_types.len())
        .map(|interface| mir::Type::Interface(mir::InterfaceTypeId(interface)));
    for target in classes.chain(interfaces) {
        if let Some(FuncOrDataId::Func(id)) = module.get_name(&reader_name(target)) {
            define_reader(module, compiler, program, target, id, declarations)?;
        }
    }
    Ok(())
}

fn define_reader(
    module: &mut ObjectModule,
    compiler: &mut parallel::FunctionCompiler,
    program: &mir::Program,
    target: mir::Type,
    id: FuncId,
    declarations: &DeclaredNativeItems<'_>,
) -> Result<(), BackendError> {
    let pointer = module.target_config().pointer_type();
    let mut context = module.make_context();
    context.func.signature = module
        .declarations()
        .get_function_decl(id)
        .signature
        .clone();
    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let &[address, source_type, output] = builder.block_params(entry) else {
        return Err(malformed_mir("a reading function takes three words"));
    };
    let home = BorrowHome {
        address,
        source_type,
    };
    // The function runs no Doria code, so no frame stands behind it.
    let no_frame = builder.ins().iconst(pointer, 0);
    let mut resources =
        LoweringResources::between_functions(module, program, declarations, no_frame);
    with_borrow_home_type(
        &mut builder,
        home,
        target,
        &mut resources,
        |builder, source, resources| {
            let value = read_storage(builder, home, source, target, resources)?;
            store_lowered_to_address(builder, program, target, output, value, pointer)
        },
    )?;
    builder.ins().return_(&[]);
    builder.seal_all_blocks();
    builder.finalize(module.target_config());
    compiler.submit(id, context)
}

#[cfg(test)]
mod tests {
    use cranelift_object::object::{File, Object, ObjectSection, ObjectSymbol};

    /// The size of the code of `measure`, with `classes` classes behind the
    /// interface and the open class it uses.
    fn code_size(classes: usize) -> u64 {
        let mut source = String::from(
            "interface Shape { function area(): int; }
             open class Animal { open function legs(): int { return 0; } }\n",
        );
        let mut calls = String::new();
        for index in 0..classes {
            source.push_str(&format!(
                "class Shape{index} implements Shape {{ function area(): int {{ return {index}; }} }}
                 class Animal{index} extends Animal {{ override function legs(): int {{ return {index}; }} }}\n"
            ));
            calls.push_str(&format!(
                "$shapes->add(new Shape{index}()); $animals->add(new Animal{index}());\n"
            ));
        }
        source.push_str(&format!(
            "function measure(List<Shape> $shapes, List<Animal> $animals): int {{
                 writable int $total = 0;
                 foreach ($shapes as Shape $shape) {{ $total += $shape->area(); }}
                 foreach ($animals as Animal $animal) {{ $total += $animal->legs(); }}
                 return $total;
             }}
             function main(): void {{
                 writable List<Shape> $shapes = [];
                 writable List<Animal> $animals = [];
                 {calls}
                 echo measure($shapes, $animals);
             }}"
        ));
        let program = crate::lower_source_to_mir("borrowed-places.doria", source).unwrap();
        let object = super::lower_mir_to_object(&program).unwrap();
        let file = File::parse(&*object).unwrap();
        let measure = file
            .symbols()
            .find(|symbol| symbol.name().is_ok_and(|name| name.contains("measure")))
            .expect("`measure` has a symbol");
        // Only ELF states a symbol's size, so the function ends where the
        // next one in its section starts.
        let section = (file.section_by_index(measure.section_index().unwrap())).unwrap();
        let end = (file.symbols())
            .filter(|symbol| symbol.section_index() == measure.section_index())
            .map(|symbol| symbol.address())
            .filter(|&address| address > measure.address())
            .min()
            .unwrap_or(section.address() + section.size());
        (end - measure.address()).next_multiple_of(64)
    }

    /// Reading a borrowed interface value or open object once spelled out
    /// every class at each use, so code and running time grew with both.
    #[test]
    fn a_use_of_a_borrowed_value_does_not_grow_with_the_classes_it_can_have() {
        let few = code_size(2);
        let many = code_size(40);
        assert!(few > 0);
        assert_eq!(few, many);
    }
}
