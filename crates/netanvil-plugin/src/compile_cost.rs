//! Estimates how expensive it is to compile a WASM module.
//!
//! The compiler cannot be interrupted, and its time and memory can grow with
//! the square of the size of a function: a few kilobytes of code are enough to
//! keep it busy for minutes. What drives the cost are control flow, because
//! every variable has to be tracked across it, and loops in particular,
//! because each contains a check of the time limit. A module whose estimate is
//! too high is refused.

use wasmparser::{
    BlockType, FuncType, FuncValidatorAllocations, FunctionBody, Operator, Parser, Payload,
    ValidPayload, Validator,
};

use crate::error::{PluginError, Result};

/// Up to a few seconds of compilation. The unit is roughly one variable that
/// has to be tracked across one branch. Real programs of two megabytes pass.
const MAX_COST: u64 = 20_000_000;

/// For every function: its frame, its entry points and bookkeeping.
const FUNCTION_COST: u64 = 1000;
/// Every byte of code.
const BYTE_COST: u64 = 4;
/// Every call, for saving registers.
const CALL_COST: u64 = 20;
/// The parameters and results of a call or function. Thousands of them take
/// more than proportionally long.
fn values_cost(values: u64) -> u64 {
    values * (12 + values / 8)
}
/// Every pair of loops in the same function.
const LOOP_PAIR_COST: u64 = 20;

pub(crate) fn check_compile_cost(wasm: &[u8]) -> Result<()> {
    let invalid = |e| PluginError::Wasm(format!("compile: {e}"));
    let mut cost = Cost::default();
    let mut validator = Validator::new();
    let mut allocations = FuncValidatorAllocations::default();
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload.map_err(invalid)?;
        if let Payload::TypeSection(types) = &payload {
            for ty in types.clone().into_iter_err_on_gc_types() {
                cost.add_type(&ty.map_err(invalid)?)?;
            }
        }
        if let ValidPayload::Func(function, body) = validator.payload(&payload).map_err(invalid)? {
            let mut function = function.into_validator(allocations);
            cost.add_function(&mut function, &body)?;
            allocations = function.into_allocations();
        }
    }
    Ok(())
}

#[derive(Default)]
struct Cost {
    total: u64,
    /// Cost of the parameters and results of every type.
    types: Vec<u64>,
}

impl Cost {
    fn add(&mut self, cost: u64) -> Result<()> {
        self.total = self.total.saturating_add(cost);
        if self.total > MAX_COST {
            return Err(PluginError::Wasm(
                "the module is too large or too complex to compile it within the time limit".into(),
            ));
        }
        Ok(())
    }

    fn add_type(&mut self, ty: &FuncType) -> Result<()> {
        let arity = values_cost((ty.params().len() + ty.results().len()) as u64);
        self.types.push(arity);
        self.add(FUNCTION_COST + arity)
    }

    fn arity(&self, ty: u32) -> u64 {
        self.types.get(ty as usize).copied().unwrap_or(0)
    }

    fn add_function(
        &mut self,
        function: &mut wasmparser::FuncValidator<wasmparser::ValidatorResources>,
        body: &FunctionBody,
    ) -> Result<()> {
        use wasmparser::WasmModuleResources;

        let invalid = |e| PluginError::Wasm(format!("compile: {e}"));
        let mut reader = body.get_binary_reader();
        self.add(FUNCTION_COST + reader.bytes_remaining() as u64 * BYTE_COST)?;
        function.read_locals(&mut reader).map_err(invalid)?;
        let locals = u64::from(function.len_locals());
        let ty = function
            .resources()
            .type_index_of_function(function.index());
        self.add(locals + self.arity(ty.unwrap_or(0)))?;
        let mut loops = 0;
        while !reader.eof() {
            let at = reader.original_position();
            let operator = reader.read_operator().map_err(invalid)?;
            let live = locals + u64::from(function.operand_stack_height());
            let cost = match &operator {
                Operator::Loop { blockty } => {
                    loops += 1;
                    live + self.block_arity(blockty) + loops * LOOP_PAIR_COST
                }
                Operator::Block { blockty } | Operator::If { blockty } => {
                    live + self.block_arity(blockty)
                }
                Operator::Br { .. } | Operator::BrIf { .. } | Operator::Else => live,
                Operator::BrTable { targets } => (u64::from(targets.len()) + 1) * live,
                Operator::Call { function_index } | Operator::ReturnCall { function_index } => {
                    let ty = function.resources().type_index_of_function(*function_index);
                    CALL_COST + self.arity(ty.unwrap_or(0))
                }
                Operator::CallIndirect { type_index, .. }
                | Operator::ReturnCallIndirect { type_index, .. } => {
                    CALL_COST + self.arity(*type_index)
                }
                _ => 0,
            };
            self.add(cost)?;
            function.op(at, &operator).map_err(invalid)?;
        }
        function.finish(reader.original_position()).map_err(invalid)
    }

    fn block_arity(&self, ty: &BlockType) -> u64 {
        match ty {
            BlockType::FuncType(ty) => self.arity(*ty),
            _ => 0,
        }
    }
}
