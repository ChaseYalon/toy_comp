use super::tir::ir::BlockId;
use crate::{
    codegen::{
        SSAValue,
        ctla::aliasing::AliasAndEncapsulationTracker,
        tir::ir::{
            Block, Function, HeapAllocation, OwnedCallArg, TIR, TirBuilder, TirType, ValueId,
        },
    },
    driver::Driver,
    errors::ToyError,
};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::{cell::RefCell, io::Write};
pub mod aliasing;
pub mod cfg;
use cfg::{CFGBlock, CFGFunction, EscapeType};
use serde::{Deserialize, Serialize};
use std::fs;
pub struct CTLA {
    builder: Rc<RefCell<TirBuilder>>,
    cfg_functions: Vec<CFGFunction>,
    alias_detector: AliasAndEncapsulationTracker,
    original_text: Option<String>,
    /// function name -> (phi result value id -> (predecessor block, operand value id) list).
    /// Cached so phi-chain walks are O(1) lookups instead of scanning all instructions per step.
    phi_operands_by_func: HashMap<String, HashMap<ValueId, Vec<(BlockId, ValueId)>>>,
    /// function name -> set of blocks containing a non-returning panic call.
    panic_blocks_by_func: HashMap<String, HashSet<BlockId>>,
    stats: Option<CTLAStats>,
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct OwnedField {
    pub index: usize,
    pub is_array: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FunctionSummary {
    pub name: String,
    pub aliased_parameters: Vec<usize>,
    pub encapsulated_parameters: Vec<usize>,
    pub escaped_parameters: Vec<usize>,
    #[serde(default)]
    pub return_owned_fields: Vec<OwnedField>,
    /// (arr_param_idx, elem_param_idx): this function stores param[elem] into param[arr]
    #[serde(default)]
    pub param_encapsulates_pairs: Vec<(usize, usize)>,
}
impl FunctionSummary {
    pub fn new(
        name: String,
        aliased_parameters: Vec<usize>,
        encapsulated_parameters: Vec<usize>,
        escaped_parameters: Vec<usize>,
        return_owned_fields: Vec<OwnedField>,
        param_encapsulates_pairs: Vec<(usize, usize)>,
    ) -> FunctionSummary {
        return FunctionSummary {
            name: name,
            aliased_parameters,
            encapsulated_parameters,
            escaped_parameters,
            return_owned_fields,
            param_encapsulates_pairs,
        };
    }
}
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CTLAStats {
    // Compile-time fields populated by CTLA
    pub alloc_count: u64,
    pub alias_count: u64,
    pub encap_count: u64,
    /// Fraction (0.0–1.0) of allocations that escape their creating function
    pub escape_func_pct: f64,
    /// Fraction (0.0–1.0) of allocations that escape their creating module
    pub escape_mod_pct: f64,
    /// Total fixed-point iterations across all alias propagation passes
    pub fp_iters: u64,
    /// Wallclock time taken by `CTLA::analyze`, in nanoseconds
    pub ctla_wallclock_ns: u64,
    // Runtime fields filled in by the runtime after execution
    pub escape_prog_pct: Option<f64>,
    pub total_bytes: Option<u64>,
    pub malloc_calls: Option<u64>,
    pub lifetime_mean_ns: Option<u64>,
    pub lifetime_median_ns: Option<u64>,
    pub lifetime_min_ns: Option<u64>,
    pub lifetime_max_ns: Option<u64>,
    /// Total wallclock runtime of the compiled program, in nanoseconds
    pub program_runtime_ns: Option<u64>,
}

/// Current on-disk `.ctla` summary schema version. Bump whenever the meaning or shape of a
/// `FunctionSummary` field changes so stale blobs are ignored on load (see `Driver`). v3 split
/// `encapsulated_parameters` from `aliased_parameters` (element-reads vs whole-value aliases).
pub const CTLA_SCHEMA_VERSION: u64 = 3;
/// Name suffix for the borrowed clone of an encapsulating wrapper (see
/// `emit_borrowed_wrapper_variants` / `mark_wrapper_writes_borrowed`). Importers derive the clone
/// name from the original by appending this, so it must stay in sync on both sides.
pub const BORROWED_WRAPPER_SUFFIX: &str = "__borrowed";
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CTLASchema {
    pub schema_version: u64,
    pub summaries: Vec<FunctionSummary>,
    pub input_hash: String,
    pub module_name: String,
}
impl CTLASchema {
    pub fn new(
        schema_version: u64,
        summaries: Vec<FunctionSummary>,
        input_hash: String,
        module_name: String,
    ) -> CTLASchema {
        return CTLASchema {
            schema_version,
            summaries,
            input_hash,
            module_name,
        };
    }
}
//COMPILE TIME LIFETIME ANALYSIS
impl CTLA {
    pub fn new() -> CTLA {
        let b = Rc::new(RefCell::new(TirBuilder::new()));
        let alias_detector = AliasAndEncapsulationTracker::new(&b);

        CTLA {
            builder: b,
            cfg_functions: vec![],
            alias_detector,
            original_text: None,
            phi_operands_by_func: HashMap::new(),
            panic_blocks_by_func: HashMap::new(),
            stats: None,
        }
    }

    pub fn stats(&self) -> Option<&CTLAStats> {
        self.stats.as_ref()
    }

    /// Builds the per-function phi-operand and panic-block indexes from the current builder.
    /// Must be called after `self.builder` is populated and before any phi-chain walks.
    fn build_phi_index(&mut self) {
        let mut phi_operands_by_func: HashMap<String, HashMap<ValueId, Vec<(BlockId, ValueId)>>> =
            HashMap::new();
        let mut panic_blocks_by_func: HashMap<String, HashSet<BlockId>> = HashMap::new();

        let builder = self.builder.borrow();
        for f in &builder.funcs {
            let func_name = (*f.name).clone();
            let phi_map = phi_operands_by_func.entry(func_name.clone()).or_default();
            let panic_set = panic_blocks_by_func.entry(func_name).or_default();
            for block in &f.body {
                let mut block_has_panic = false;
                for ins in &block.ins {
                    match ins {
                        TIR::Phi(out_id, block_ids, vals) => {
                            let operands: Vec<(BlockId, ValueId)> = block_ids
                                .iter()
                                .zip(vals.iter())
                                .map(|(bid, v)| (*bid, v.val))
                                .collect();
                            phi_map.insert(*out_id, operands);
                        }
                        TIR::CallExternFunction(_, name, _, _, _, _)
                            if **name == *"std::sys::panic_str" =>
                        {
                            block_has_panic = true;
                        }
                        _ => {}
                    }
                }
                if block_has_panic {
                    panic_set.insert(block.id);
                }
            }
        }
        drop(builder);

        self.phi_operands_by_func = phi_operands_by_func;
        self.panic_blocks_by_func = panic_blocks_by_func;
    }

    pub fn set_external_modules(&mut self, modules: HashMap<String, Vec<FunctionSummary>>) {
        self.alias_detector.set_external_modules(modules);
    }

    pub fn set_original_text(&mut self, text: String) {
        self.original_text = Some(text);
    }
    pub fn cfg_functions(&self) -> &Vec<CFGFunction> {
        &self.cfg_functions
    }
    #[allow(unused)]
    pub fn alias_tracker(&self) -> &AliasAndEncapsulationTracker {
        &self.alias_detector
    }
    fn is_terminator_ins(&self, ins: &TIR) -> bool {
        return matches!(
            ins,
            TIR::Ret(_, _) | TIR::JumpCond(_, _, _, _) | TIR::JumpBlockUnCond(_, _)
        );
    }
    ///checks whether some SSA value could refer to a specific allocation, but only by following phi chains.
    fn value_may_be_allocation_via_phi(
        &self,
        func: &Function,
        value_id: ValueId,
        alloc: &HeapAllocation,
        visited: &mut HashSet<ValueId>,
    ) -> bool {
        let seeds = HashSet::from([alloc.alloc_ins.val]);
        self.value_may_match_seed_via_phi(func, value_id, &seeds, visited)
    }
    fn value_may_match_seed_via_phi(
        &self,
        func: &Function,
        value_id: ValueId,
        seeds: &HashSet<ValueId>,
        visited: &mut HashSet<ValueId>,
    ) -> bool {
        if seeds.contains(&value_id) {
            return true;
        }
        if visited.contains(&value_id) {
            return false;
        }
        visited.insert(value_id);

        let Some(func_phis) = self.phi_operands_by_func.get(func.name.as_str()) else {
            return false;
        };
        // A value id absent from the phi index is either not a phi or doesn't exist;
        // either way it cannot match a seed by following phi chains.
        let Some(operands) = func_phis.get(&value_id) else {
            return false;
        };

        let panic_blocks = self.panic_blocks_by_func.get(func.name.as_str());
        operands.iter().any(|(bid, v)| {
            if panic_blocks.is_some_and(|pb| pb.contains(bid)) {
                return false;
            }
            self.value_may_match_seed_via_phi(func, *v, seeds, visited)
        })
    }
    fn allocation_protected_values_in_function(
        &self,
        alloc: &HeapAllocation,
        function_name: &str,
    ) -> HashSet<ValueId> {
        let mut protected_ids: HashSet<ValueId> = HashSet::new();

        if alloc.function.as_ref() == function_name {
            protected_ids.insert(alloc.alloc_ins.val);
        }

        alloc
            .refs
            .iter()
            .filter(|(f, _, _)| f.as_ref() == function_name)
            .for_each(|(_, _, value_id)| {
                protected_ids.insert(*value_id);
            });

        alloc
            .aliases
            .iter()
            .filter(|(f, _, _)| f.as_str() == function_name)
            .for_each(|(_, _, value_id)| {
                protected_ids.insert(*value_id);
            });

        alloc
            .encapsulators
            .iter()
            .filter(|(f, _, _)| f.as_str() == function_name)
            .for_each(|(_, _, value_id)| {
                protected_ids.insert(*value_id);
            });

        protected_ids
    }
    fn allocation_tracked_blocks_in_function(
        &self,
        alloc: &HeapAllocation,
        function_name: &str,
    ) -> HashSet<BlockId> {
        let mut tracked_blocks: HashSet<BlockId> = HashSet::new();

        if alloc.function.as_ref() == function_name {
            tracked_blocks.insert(alloc.block);
        }

        alloc
            .refs
            .iter()
            .filter(|(f, _, _)| f.as_ref() == function_name)
            .for_each(|(_, b, _)| {
                tracked_blocks.insert(*b);
            });

        alloc
            .aliases
            .iter()
            .filter(|(f, _, _)| f.as_str() == function_name)
            .for_each(|(_, b, _)| {
                tracked_blocks.insert(*b);
            });

        alloc
            .encapsulators
            .iter()
            .filter(|(f, _, _)| f.as_str() == function_name)
            .for_each(|(_, b, _)| {
                tracked_blocks.insert(*b);
            });

        tracked_blocks
    }

    /// Finds the exact index in a given block where it is safe to insert a free call
    /// Assumes the block is the correct place for the free
    fn free_insertion_index_for_block(
        &self,
        func: &Function,
        block_id: BlockId,
        alloc: &HeapAllocation,
    ) -> usize {
        let block = func.body.iter().find(|b| b.id == block_id).unwrap();
        let protected_ids = self.allocation_protected_values_in_function(alloc, func.name.as_ref());

        let last_ref_idx = block
            .ins
            .iter()
            .enumerate()
            .filter(|(_, ins)| self.instruction_uses_any_value(ins, &protected_ids))
            .map(|(idx, _)| idx)
            .max();

        let terminator_idx = block
            .ins
            .last()
            .and_then(|ins| self.is_terminator_ins(ins).then_some(block.ins.len() - 1));

        let mut insertion_idx = match last_ref_idx {
            Some(idx) => idx + 1,
            None => terminator_idx.unwrap_or(block.ins.len()),
        };

        let has_same_func_encapsulator =
            alloc.encapsulators.iter().any(|(f, _, _)| *f == *func.name);
        // A struct allocation must outlive every value read out of its fields (a field read-out
        // aliases the field's heap content, which the owned-field deep-free reclaims). Those
        // read-out values can be used anywhere in the block (e.g. `println(p.s)`), so place the
        // struct free — and the owned-field frees spliced before it — at the block terminator.
        let is_struct_alloc = self.alloc_type_to_free_func(alloc) == "toy_free_struct";
        if has_same_func_encapsulator || is_struct_alloc {
            insertion_idx = terminator_idx.unwrap_or(block.ins.len());
        }

        // LLVM requires phi nodes to be grouped at the top of a basic block. If the
        // chosen insertion point lands inside the phi prologue, advance past it.
        let first_non_phi_idx = block
            .ins
            .iter()
            .position(|ins| !matches!(ins, TIR::Phi(_, _, _)))
            .unwrap_or(block.ins.len());
        if insertion_idx < first_non_phi_idx {
            insertion_idx = first_non_phi_idx;
        }

        if let Some(term_idx) = terminator_idx {
            if insertion_idx > term_idx {
                insertion_idx = term_idx;
            }
        }

        return insertion_idx;
    }
    fn block_returns_allocation_or_alias(
        &self,
        func: &Function,
        block_id: BlockId,
        alloc: &HeapAllocation,
    ) -> bool {
        let Some(block) = func.body.iter().find(|b| b.id == block_id) else {
            return false;
        };
        let Some(TIR::Ret(_, ret_val)) = block.ins.last() else {
            return false;
        };
        if ret_val.ty.is_none() {
            return false;
        }

        let protected_ids = self.allocation_protected_values_in_function(alloc, func.name.as_ref());
        if protected_ids.contains(&ret_val.val) {
            let ret_is_phi = func
                .body
                .iter()
                .flat_map(|b| b.ins.iter())
                .any(|ins| ins.get_id() == ret_val.val && matches!(ins, TIR::Phi(_, _, _)));
            if !ret_is_phi {
                return true;
            }
        }

        let mut visited = HashSet::new();
        self.value_may_be_allocation_via_phi(func, ret_val.val, alloc, &mut visited)
    }
    /// Determines if the given instruction references any of the value or any of its aliases
    fn instruction_uses_any_value(&self, ins: &TIR, aliases: &HashSet<ValueId>) -> bool {
        let uses = |value: &SSAValue| aliases.contains(&value.val);
        return match ins {
            TIR::ItoF(_, value, _) => uses(value),
            TIR::NumericInfix(_, left, right, _) => uses(left) || uses(right),
            TIR::BoolInfix(_, left, right, _) => uses(left) || uses(right),
            TIR::JumpCond(_, cond, _, _) => uses(cond),
            TIR::Ret(_, value) => uses(value),
            TIR::CallLocalFunction(_, _, params, _, _)
            | TIR::CallExternFunction(_, _, params, _, _, _)
            | TIR::CreateStructLiteral(_, _, params)
            | TIR::Phi(_, _, params) => params.iter().any(uses),
            TIR::CallFuncPtr(_, callable, params, _, _) => {
                uses(callable) || params.iter().any(uses)
            }
            TIR::ReadStructLiteral(_, struct_value, _) => uses(struct_value),
            TIR::WriteStructLiteral(_, struct_value, _, new_value) => {
                uses(struct_value) || uses(new_value)
            }
            TIR::Not(_, value) => uses(value),
            TIR::IConst(_, _, _)
            | TIR::FConst(_, _, _)
            | TIR::JumpBlockUnCond(_, _)
            | TIR::CreateStructInterface(_, _, _)
            | TIR::GlobalString(_, _)
            | TIR::FuncPtr(_, _) => false,
        };
    }

    /// The runtime deallocators CTLA itself inserts. Passing an allocation to one of these frees it;
    /// it is never an escape, so escape analysis must ignore these call sites (they may already be
    /// present when analysis re-runs, e.g. during stats computation).
    fn is_free_func_name(name: &str) -> bool {
        matches!(
            name,
            "toy_free"
                | "toy_free_arr"
                | "toy_deep_free_arr"
                | "toy_free_struct"
        )
    }

    /// The per-field struct ownership bookkeeping calls CTLA inserts (see
    /// `instrument_struct_ownership`). They take no ownership of their struct argument and never let
    /// it escape, so raw "is this value passed to a call" escape scans must ignore them.
    fn is_struct_ownership_call(name: &str) -> bool {
        matches!(
            name,
            "toy_struct_init_owned"
                | "toy_struct_init_types"
                | "toy_struct_set_owned"
                | "toy_struct_free_field_if_owned"
                | "toy_struct_forget"
        )
    }

    /// True when this "allocation" is actually the result of a call that returns an alias of one of
    /// its arguments and owns no fields of its own (e.g. `read_rand` returning an array element). It
    /// points into existing memory, so it is not a fresh allocation: it must not be freed, and it
    /// does not escape anything.
    fn allocation_is_returned_param_alias(&self, alloc: &HeapAllocation) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *alloc.function) else {
            return false;
        };
        let alloc_ins = func
            .body
            .iter()
            .flat_map(|b| b.ins.iter())
            .find(|ins| ins.get_id() == alloc.alloc_ins.val);
        let Some(
            TIR::CallLocalFunction(_, callee_name, params, _, _)
            | TIR::CallExternFunction(_, callee_name, params, _, _, _),
        ) = alloc_ins
        else {
            return false;
        };
        let summary = self
            .cfg_functions
            .iter()
            .find(|f| *f.func.name == **callee_name)
            .map(|f| (f.returns_alias_of_parameter.clone(), f.return_owned_fields.clone()))
            .or_else(|| {
                self.alias_detector
                    .get_external_summary(callee_name.as_ref())
                    .map(|s| (s.aliased_parameters.clone(), s.return_owned_fields.clone()))
            });
        match summary {
            Some((aliased_params, owned_fields)) => {
                owned_fields.is_empty()
                    && aliased_params.iter().any(|idx| params.get(*idx).is_some())
            }
            None => false,
        }
    }

    /// True when this allocation (or one of its same-function aliases) is stored into an array as
    /// the element argument of a `toy_write_to_arr` call. Such values are owned by the array and
    /// reclaimed via the array's deep-free (survivors) or the runtime's eviction free (overwritten
    /// elements) — never by a per-element free, which would double-free.
    fn allocation_written_into_array(&self, alloc: &HeapAllocation) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *alloc.function) else {
            return false;
        };
        let mut value_ids: HashSet<ValueId> = HashSet::new();
        value_ids.insert(alloc.alloc_ins.val);
        for (f, _, v) in &alloc.aliases {
            if *f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        for (f, _, v) in &alloc.refs {
            if **f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        // A struct's fields alias it, but only the struct itself is an element of a struct array.
        let is_struct = self.alloc_type_to_free_func(alloc) == "toy_free_struct";
        // Only structurally reachable writes can place the value into the array. Conditionally
        // executed writes are NOT filtered here (we never predict a branch) — they are handled by
        // the dominance borrow, which leaves such a value its own free.
        let reachable = self.reachable_blocks(func);
        // Direct writes: the value is the elem arg of a toy_write_to_arr in this function
        // (e.g. `arr[i] = x` or an array literal).
        let direct = func
            .body
            .iter()
            .filter(|b| reachable.contains(&b.id))
            .flat_map(|b| b.ins.iter())
            .any(|ins| {
            if let TIR::CallExternFunction(_, name, params, _, _, _) = ins {
                if name.as_ref() != "toy_write_to_arr" {
                    return false;
                }
                if !params.get(1).is_some_and(|p| value_ids.contains(&p.val)) {
                    return false;
                }
                // str / nested-array / struct (code 8) elements are array-owned under the
                // eviction+deep-free model.
                let code = params
                    .get(3)
                    .and_then(|p| self.resolve_iconst(&alloc.function, p.val));
                matches!(code, Some(0) | Some(4) | Some(5) | Some(6) | Some(7))
                    || (is_struct && code == Some(8))
            } else {
                false
            }
        });
        if direct {
            return true;
        }
        // Wrapper writes: the value is encapsulated into a local array via a wrapper call
        // (e.g. fuzz.write_arr), captured by the encapsulator set rather than a direct call.
        // The array owns it, so suppress its per-element free.
        alloc.encapsulators.iter().any(|(f, _, enc_v)| {
            if f != alloc.function.as_ref() {
                return false;
            }
            // Skip self-encapsulation: reading an element out of an array and writing it back makes
            // the array appear encapsulated by itself — that must not suppress the array's own free.
            if *enc_v == alloc.alloc_ins.val || value_ids.contains(enc_v) {
                return false;
            }
            // The encapsulating array must live on a reachable path; an array created only inside a
            // dead branch never captures the value at runtime.
            let Some(enc_block) = func
                .body
                .iter()
                .find(|b| b.ins.iter().any(|i| i.get_id() == *enc_v))
            else {
                return false;
            };
            if !reachable.contains(&enc_block.id) {
                return false;
            }
            let Some(TIR::CallExternFunction(_, name, params, _, _, _)) =
                enc_block.ins.iter().find(|i| i.get_id() == *enc_v)
            else {
                return false;
            };
            if name.as_ref() != "toy_malloc_arr" {
                return false;
            }
            let code = params
                .get(1)
                .and_then(|p| self.resolve_iconst(&alloc.function, p.val));
            matches!(code, Some(0) | Some(4) | Some(5) | Some(6) | Some(7))
                || (is_struct && code == Some(8))
        })
    }

    /// True when every local array that owns this value will be shallow-freed — its elements
    /// escape (a caller-owned value shares a slot), so `alloc_type_to_free_func` picks
    /// `toy_free_arr` over the deep-free. A shallow-freed array can never reclaim this value, so
    /// ownership must stay with the value itself: its writes get marked borrowed and it keeps its
    /// own free, otherwise the shallow free skips it and it leaks (invariant 6).
    fn written_only_into_shallow_freed_arrays(&self, alloc: &HeapAllocation) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *alloc.function) else {
            return false;
        };
        let mut value_ids: HashSet<ValueId> = HashSet::new();
        value_ids.insert(alloc.alloc_ins.val);
        for (f, _, v) in &alloc.aliases {
            if *f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        for (f, _, v) in &alloc.refs {
            if **f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        let mut dest_arrays: HashSet<ValueId> = HashSet::new();
        for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
            if let TIR::CallExternFunction(_, name, params, _, _, _) = ins {
                if name.as_ref() == "toy_write_to_arr"
                    && params.get(1).is_some_and(|p| value_ids.contains(&p.val))
                {
                    if let Some(arr) = params.first() {
                        dest_arrays.insert(arr.val);
                    }
                }
            }
        }
        for (f, _, enc_v) in &alloc.encapsulators {
            if f == alloc.function.as_ref() && !value_ids.contains(enc_v) {
                let is_local_arr = func.body.iter().flat_map(|b| b.ins.iter()).any(|i| {
                    i.get_id() == *enc_v
                        && matches!(i, TIR::CallExternFunction(_, n, _, _, _, _) if n.as_ref() == "toy_malloc_arr")
                });
                if is_local_arr {
                    dest_arrays.insert(*enc_v);
                }
            }
        }
        if dest_arrays.is_empty() {
            return false;
        }
        // Reader callees: any call that reads an element out of its array argument (the builtin
        // read, and wrappers with an encapsulated-parameters summary, e.g. fuzz.read_rand).
        let mut elem_read: HashMap<String, Vec<usize>> = HashMap::new();
        elem_read.insert("toy_read_from_arr".to_string(), vec![0]);
        for cfg_f in &self.cfg_functions {
            if !cfg_f.parameter_encapsulates.is_empty() {
                elem_read.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.parameter_encapsulates.clone(),
                );
            }
        }
        for summaries in self.alias_detector.external_modules.values() {
            for s in summaries {
                if !s.encapsulated_parameters.is_empty() {
                    elem_read.insert(s.name.clone(), s.encapsulated_parameters.clone());
                }
            }
        }
        dest_arrays.iter().all(|arr_val| {
            let Some(arr_block) = func
                .body
                .iter()
                .find(|b| b.ins.iter().any(|i| i.get_id() == *arr_val))
                .map(|b| b.id)
            else {
                // Param or unknown destination: caller-owned, handled by the param path.
                return false;
            };
            // If anything is ever read (or swapped) out of the destination, this value may be
            // the element that left — its new holder reclaims it (invariant 1) and the dynamic
            // read index means we can't tell which slot escaped. Only a never-read shallow-freed
            // array is guaranteed to strand its owned elements.
            let arr_read_out = func.body.iter().flat_map(|b| b.ins.iter()).any(|ins| {
                let (name, params) = match ins {
                    TIR::CallExternFunction(_, n, p, _, _, _) => (n, p),
                    TIR::CallLocalFunction(_, n, p, _, _) => (n, p),
                    _ => return false,
                };
                elem_read.get(name.as_ref()).is_some_and(|idxs| {
                    idxs.iter()
                        .any(|&k| params.get(k).is_some_and(|p| p.val == *arr_val))
                })
            });
            if arr_read_out {
                return false;
            }
            // A minimal view of the destination array is enough for the escape patterns here;
            // if it under-matches we just keep today's (array-owns) behavior.
            let dest_alloc = HeapAllocation {
                block: arr_block,
                function: alloc.function.clone(),
                alloc_ins: SSAValue {
                    val: *arr_val,
                    ty: None,
                },
                allocation_id: 0,
                refs: vec![],
                aliases: BTreeSet::new(),
                encapsulators: BTreeSet::new(),
            };
            self.array_elements_escape(&dest_alloc)
        })
    }

    /// True when this allocation is itself an element read out of an array — its defining
    /// instruction is a `toy_read_from_arr` or a reader wrapper (one whose
    /// `encapsulated_parameters` is non-empty, e.g. `fuzz.read_rand`). Such a value is not a
    /// fresh allocation: it points into the array's memory and is reclaimed by the array's
    /// deep-free, so it must never be freed independently — even if it is also used elsewhere
    /// (e.g. passed to `toy_concat`).
    fn allocation_is_array_element_read(&self, alloc: &HeapAllocation) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *alloc.function) else {
            return false;
        };
        self.value_is_array_element_read(func, alloc.alloc_ins.val)
    }

    /// True when `val`'s defining instruction reads an element out of an array (the
    /// `toy_read_from_arr` builtin, or a reader wrapper whose `encapsulated_parameters` is
    /// non-empty, e.g. `fuzz.read_rand`). The produced value points into the source array's memory
    /// and is reclaimed by that array's deep-free, so any encapsulator that receives it (an array
    /// slot or a struct field) must borrow — never own — it, or the element is double-freed.
    fn value_is_array_element_read(&self, func: &Function, val: ValueId) -> bool {
        let callee = func
            .body
            .iter()
            .flat_map(|b| b.ins.iter())
            .find(|i| i.get_id() == val)
            .and_then(|ins| match ins {
                TIR::CallExternFunction(_, name, _, _, _, _)
                | TIR::CallLocalFunction(_, name, _, _, _) => Some(name.as_ref().as_str()),
                _ => None,
            });
        let Some(callee) = callee else {
            return false;
        };
        if callee == "toy_read_from_arr" {
            return true;
        }
        let local_reader = self
            .cfg_functions
            .iter()
            .any(|f| *f.func.name == *callee && !f.parameter_encapsulates.is_empty());
        let extern_reader = self
            .alias_detector
            .external_modules
            .values()
            .flatten()
            .any(|s| s.name == callee && !s.encapsulated_parameters.is_empty());
        local_reader || extern_reader
    }

    /// True when `val` is `toy_read_from_arr(src, _)` and `src` came straight from an OPAQUE extern
    /// call — an FFI function with no CTLA summary (e.g. `toy_fs_read_dir`). By FFI convention such
    /// arrays never own their elements (`should_free_subelements` stays false and CTLA frees them as
    /// scalars), so the source array will never reclaim the element and an encapsulating struct is
    /// its only owner.
    fn element_read_from_opaque_extern_array(&self, func: &Function, val: ValueId) -> bool {
        let find_ins = |id: ValueId| {
            func.body
                .iter()
                .flat_map(|b| b.ins.iter())
                .find(|i| i.get_id() == id)
        };
        let Some(TIR::CallExternFunction(_, name, args, _, _, _)) = find_ins(val) else {
            return false;
        };
        if name.as_ref() != "toy_read_from_arr" {
            return false;
        }
        let Some(TIR::CallExternFunction(_, src_name, _, _, _, _)) =
            args.first().and_then(|src| find_ins(src.val))
        else {
            return false;
        };
        let src_name = src_name.as_ref().as_str();
        let managed_builtin = self.is_array_allocation_call_name(src_name)
            || matches!(
                src_name,
                "toy_arr_concat" | "toy_read_from_arr"
            );
        if managed_builtin {
            return false;
        }
        let has_summary = self
            .cfg_functions
            .iter()
            .any(|f| *f.func.name == src_name)
            || self
                .alias_detector
                .external_modules
                .values()
                .flatten()
                .any(|s| s.name == src_name);
        !has_summary
    }

    /// True when this allocation has a use independent of being written into an array — e.g. it is a
    /// named value referenced again after the array write (`let y = ..; arr = [y]; .. y ..`), or
    /// passed elsewhere. Such a value is owned by its own binding, not the array, so its array slot
    /// must be borrowed (the array must not free it) and it is reclaimed via its own free site.
    fn allocation_used_outside_array(&self, alloc: &HeapAllocation) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *alloc.function) else {
            return false;
        };
        let mut value_ids: HashSet<ValueId> = HashSet::new();
        value_ids.insert(alloc.alloc_ins.val);
        for (f, _, v) in &alloc.aliases {
            if *f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        // Two slots encapsulate it, so neither can be its sole owner.
        let owned_slot_writes = func
            .body
            .iter()
            .flat_map(|b| b.ins.iter())
            .filter(|ins| {
                matches!(ins, TIR::CallExternFunction(_, name, params, _, _, _)
                    if name.as_str() == "toy_write_to_arr"
                        && params.get(1).is_some_and(|p| value_ids.contains(&p.val)))
            })
            .count();
        if owned_slot_writes > 1 {
            return true;
        }
        // Functions that write an elem param into an array param (wrappers like fuzz.write_arr),
        // keyed by name -> the elem param positions. Sourced from local CFG summaries and external
        // module summaries; the array-write builtins are the direct base case.
        let mut write_elem_positions: HashMap<String, Vec<usize>> = HashMap::new();
        for cfg_f in &self.cfg_functions {
            if !cfg_f.param_encapsulates_pairs.is_empty() {
                write_elem_positions.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.param_encapsulates_pairs.iter().map(|(_, e)| *e).collect(),
                );
            }
        }
        // Argument positions of `name` that are array containers (the array being written/read), and
        // positions that are elements written into an array. A use of the value at any of these is
        // array plumbing, not an independent use. Sourced from local + external summaries.
        let array_arg_positions = |name: &str| -> (Vec<usize>, Vec<usize>) {
            let pairs = self
                .cfg_functions
                .iter()
                .find(|c| *c.func.name == *name)
                .map(|c| c.param_encapsulates_pairs.clone())
                .or_else(|| {
                    self.alias_detector
                        .get_external_summary(name)
                        .map(|s| s.param_encapsulates_pairs.clone())
                });
            let alias_of = self
                .cfg_functions
                .iter()
                .find(|c| *c.func.name == *name)
                .map(|c| c.returns_alias_of_parameter.clone())
                .or_else(|| {
                    self.alias_detector
                        .get_external_summary(name)
                        .map(|s| s.aliased_parameters.clone())
                })
                .unwrap_or_default();
            let mut containers = alias_of; // read wrappers (e.g. read_rand) alias the array param
            let mut elems = vec![];
            if let Some(pairs) = pairs {
                for (a, e) in pairs {
                    containers.push(a);
                    elems.push(e);
                }
            }
            (containers, elems)
        };
        // Instruction ids that are array-internal uses of this allocation — it is the array being
        // written/read (container), or the element written into an array — directly via the builtins
        // or through a wrapper call. These are array plumbing, not independent uses.
        let array_internal_ids: HashSet<ValueId> = func
            .body
            .iter()
            .flat_map(|b| b.ins.iter())
            .filter_map(|ins| match ins {
                TIR::CallExternFunction(id, name, params, _, _, _)
                    if matches!(
                        name.as_str(),
                        "toy_write_to_arr"
                            | "toy_write_to_arr_borrowed"
                            | "toy_read_from_arr"
                            | "toy_arrlen"
                            | "toy_arr_concat"
                    ) && (params.get(0).is_some_and(|p| value_ids.contains(&p.val))
                        || params.get(1).is_some_and(|p| value_ids.contains(&p.val))) =>
                {
                    Some(*id)
                }
                TIR::CallExternFunction(id, name, _, _, _, _)
                    if Self::is_struct_ownership_call(name.as_str()) =>
                {
                    Some(*id)
                }
                TIR::CallExternFunction(id, name, args, _, _, _)
                | TIR::CallLocalFunction(id, name, args, _, _) => {
                    let (containers, elems) = array_arg_positions(name.as_str());
                    containers
                        .iter()
                        .chain(elems.iter())
                        .any(|&p| args.get(p).is_some_and(|a| value_ids.contains(&a.val)))
                        .then_some(*id)
                }
                _ => None,
            })
            .collect();
        // Any instruction that consumes this value as an operand — other than the allocation itself
        // and its array writes — keeps the value live independently of the array.
        func.body.iter().flat_map(|b| b.ins.iter()).any(|ins| {
            let id = ins.get_id();
            if id == alloc.alloc_ins.val || array_internal_ids.contains(&id) {
                return false;
            }
            Self::instruction_operand_vals(ins)
                .into_iter()
                .any(|v| value_ids.contains(&v))
        })
    }

    /// The SSA value ids this instruction consumes as operands.
    fn instruction_operand_vals(ins: &TIR) -> Vec<ValueId> {
        match ins {
            TIR::ItoF(_, v, _) | TIR::Not(_, v) | TIR::Ret(_, v) | TIR::JumpCond(_, v, _, _) => {
                vec![v.val]
            }
            TIR::ReadStructLiteral(_, v, _) => vec![v.val],
            TIR::NumericInfix(_, a, b, _) | TIR::BoolInfix(_, a, b, _) => vec![a.val, b.val],
            TIR::WriteStructLiteral(_, sv, _, nv) => vec![sv.val, nv.val],
            TIR::CallLocalFunction(_, _, args, _, _)
            | TIR::CreateStructLiteral(_, _, args)
            | TIR::Phi(_, _, args) => args.iter().map(|a| a.val).collect(),
            TIR::CallExternFunction(_, _, params, _, _, _) => {
                params.iter().map(|p| p.val).collect()
            }
            TIR::CallFuncPtr(_, fp, args, _, _) => {
                let mut v: Vec<ValueId> = vec![fp.val];
                v.extend(args.iter().map(|a| a.val));
                v
            }
            _ => vec![],
        }
    }

    /// Renames this allocation's array-write calls to their borrowed variants so the array does not
    /// free the value — the value is reclaimed via its own free site instead. Enforces disjoint
    /// single-slot ownership (each allocation owned by exactly one party).
    fn mark_array_writes_borrowed(&self, alloc: &HeapAllocation) {
        let mut builder = self.builder.borrow_mut();
        let Some(func) = builder.funcs.iter_mut().find(|f| *f.name == *alloc.function) else {
            return;
        };
        let mut value_ids: HashSet<ValueId> = HashSet::new();
        value_ids.insert(alloc.alloc_ins.val);
        for (f, _, v) in &alloc.aliases {
            if *f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        for ins in func.body.iter_mut().flat_map(|b| b.ins.iter_mut()) {
            if let TIR::CallExternFunction(_, name, params, _, _, _) = ins {
                if !params.get(1).is_some_and(|p| value_ids.contains(&p.val)) {
                    continue;
                }
                match name.as_str() {
                    "toy_write_to_arr" => {
                        *name = Box::new("toy_write_to_arr_borrowed".to_string())
                    }
                    _ => {}
                }
            }
        }
    }

    /// Marks read-back duplicate writes borrowed: a value read out of an array (`toy_read_from_arr`)
    /// and written back into an array already has an owner — its source array's other slot — so this
    /// slot only borrows it. Without this the same pointer would sit in two owned slots and the
    /// array's deep-free would reclaim it twice. Enforcing disjoint single-slot ownership at compile
    /// time is exactly what lets the runtime free skip its dedup. Runs once over every function.
    fn mark_readback_writes_borrowed(&self) {
        // Reader callees: the builtin array read plus any wrapper whose return is an element read
        // out of a param array (non-empty encapsulated-parameters summary, e.g. fuzz.read_rand).
        // A value produced by one of these is owned by its source array, so a direct write of it
        // into any array only borrows the slot.
        let mut reader_callees: HashSet<String> = HashSet::new();
        reader_callees.insert("toy_read_from_arr".to_string());
        for cfg_f in &self.cfg_functions {
            if !cfg_f.parameter_encapsulates.is_empty() {
                reader_callees.insert((*cfg_f.func.name).clone());
            }
        }
        for summaries in self.alias_detector.external_modules.values() {
            for s in summaries {
                if !s.encapsulated_parameters.is_empty() {
                    reader_callees.insert(s.name.clone());
                }
            }
        }
        let mut builder = self.builder.borrow_mut();
        for func in builder.funcs.iter_mut() {
            let readback: HashSet<ValueId> = func
                .body
                .iter()
                .flat_map(|b| b.ins.iter())
                .filter_map(|ins| match ins {
                    TIR::CallExternFunction(id, name, _, _, _, _)
                    | TIR::CallLocalFunction(id, name, _, _, _)
                        if reader_callees.contains(name.as_str()) =>
                    {
                        Some(*id)
                    }
                    _ => None,
                })
                .collect();
            for ins in func.body.iter_mut().flat_map(|b| b.ins.iter_mut()) {
                if let TIR::CallExternFunction(_, name, params, _, _, _) = ins {
                    if !params.get(1).is_some_and(|p| readback.contains(&p.val)) {
                        continue;
                    }
                    match name.as_str() {
                        "toy_write_to_arr" => {
                            *name = Box::new("toy_write_to_arr_borrowed".to_string())
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// A value read out of a struct field (`ReadStructLiteral`) is owned by that struct — the
    /// struct's `toy_struct_free_field_if_owned` reclaims it — so storing it as an element into an
    /// array only borrows the slot. Without this both the array's deep-free and the struct's
    /// field-free reclaim the same pointer (double-free). This is the struct-side mirror of
    /// `mark_readback_writes_borrowed`, which encodes the same rule for values read out of an array.
    /// Scoped to destination arrays that do NOT escape: an escaping destination must own the value
    /// (the struct disowns the field instead), otherwise the escaped slot would dangle once the
    /// struct frees the field.
    fn mark_struct_field_writes_borrowed(&self) {
        // (function name, instruction ids of writes to rebrand). Collected under an immutable
        // borrow, applied under a mutable one.
        let mut to_rebrand: Vec<(String, HashSet<ValueId>)> = vec![];
        {
            let builder = self.builder.borrow();
            for func in builder.funcs.iter() {
                let field_reads: HashSet<ValueId> = func
                    .body
                    .iter()
                    .flat_map(|b| b.ins.iter())
                    .filter_map(|ins| match ins {
                        TIR::ReadStructLiteral(id, _, _) => Some(*id),
                        _ => None,
                    })
                    .collect();
                if field_reads.is_empty() {
                    continue;
                }
                let escaping = self.escaping_values(func);
                let mut ids: HashSet<ValueId> = HashSet::new();
                for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
                    let TIR::CallExternFunction(id, name, params, _, _, _) = ins else {
                        continue;
                    };
                    if name.as_ref() != "toy_write_to_arr" {
                        continue;
                    }
                    // element being stored was read out of a struct field
                    if !params.get(1).is_some_and(|p| field_reads.contains(&p.val)) {
                        continue;
                    }
                    let Some(dest) = params.first() else { continue };
                    if escaping.contains(&dest.val) {
                        continue;
                    }
                    ids.insert(*id);
                }
                if !ids.is_empty() {
                    to_rebrand.push(((*func.name).clone(), ids));
                }
            }
        }
        if to_rebrand.is_empty() {
            return;
        }
        let mut builder = self.builder.borrow_mut();
        for (fname, ids) in to_rebrand {
            let Some(func) = builder.funcs.iter_mut().find(|f| *f.name == fname) else {
                continue;
            };
            for ins in func.body.iter_mut().flat_map(|b| b.ins.iter_mut()) {
                if let TIR::CallExternFunction(id, name, _, _, _, _) = ins {
                    if !ids.contains(id) {
                        continue;
                    }
                    match name.as_str() {
                        "toy_write_to_arr" => {
                            *name = Box::new("toy_write_to_arr_borrowed".to_string())
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// A function parameter is always caller-owned (a borrow in toy_lang), so writing it as an
    /// element into an array must not transfer ownership — the array's deep-free would otherwise
    /// reclaim the caller's value (double-free). Marks every direct write of a param value into an
    /// array borrowed, INCLUDING escaping destinations: there is nothing to transfer, because the
    /// caller keeps ownership and frees its value itself. For `return [p1]` the caller's deep-free
    /// of the returned array skips the borrowed slot (an effective shallow free), and the caller's
    /// own free then reclaims the param's value — each allocation freed exactly once. This is also
    /// what makes a nested literal like `[[p1]]` safe: only a borrowed leaf slot survives the outer
    /// deep-free's recursion, so the param is not freed here.
    fn mark_param_writes_borrowed(&self) {
        // (function name, instruction ids of writes to rebrand). Collected under an immutable
        // borrow, applied under a mutable one.
        let mut to_rebrand: Vec<(String, HashSet<ValueId>)> = vec![];
        {
            let builder = self.builder.borrow();
            for func in builder.funcs.iter() {
                let param_ids: HashSet<ValueId> = func.params.iter().map(|p| p.val).collect();
                if param_ids.is_empty() {
                    continue;
                }
                let local_arrs: HashSet<ValueId> = func
                    .body
                    .iter()
                    .flat_map(|b| b.ins.iter())
                    .filter_map(|ins| match ins {
                        TIR::CallExternFunction(id, name, _, _, _, _)
                            if name.as_ref() == "toy_malloc_arr" =>
                        {
                            Some(*id)
                        }
                        _ => None,
                    })
                    .collect();
                let mut ids: HashSet<ValueId> = HashSet::new();
                for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
                    let TIR::CallExternFunction(id, name, params, _, _, _) = ins else {
                        continue;
                    };
                    if name.as_ref() != "toy_write_to_arr" {
                        continue;
                    }
                    // element being stored is a parameter
                    if !params.get(1).is_some_and(|p| param_ids.contains(&p.val)) {
                        continue;
                    }
                    // Destination must be an array allocated in THIS function. A param destination
                    // is the caller's array — its ownership is the wrapper machinery's decision (a
                    // base encapsulating wrapper keeps its owned write; borrowed routing goes
                    // through the __borrowed clone instead). A LOCAL destination, escaping or not,
                    // must never own a caller-owned param.
                    let Some(dest) = params.first() else { continue };
                    if !local_arrs.contains(&dest.val) {
                        continue;
                    }
                    ids.insert(*id);
                }
                if !ids.is_empty() {
                    to_rebrand.push(((*func.name).clone(), ids));
                }
            }
        }
        if to_rebrand.is_empty() {
            return;
        }
        let mut builder = self.builder.borrow_mut();
        for (fname, ids) in to_rebrand {
            let Some(func) = builder.funcs.iter_mut().find(|f| *f.name == fname) else {
                continue;
            };
            for ins in func.body.iter_mut().flat_map(|b| b.ins.iter_mut()) {
                if let TIR::CallExternFunction(id, name, _, _, _, _) = ins {
                    if !ids.contains(id) {
                        continue;
                    }
                    match name.as_str() {
                        "toy_write_to_arr" => {
                            *name = Box::new("toy_write_to_arr_borrowed".to_string())
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Fixpoint set of values that leave `func`'s ownership: returned, or passed to a real
    /// function/func-ptr call. Being stored into a container — an array element OR a struct field —
    /// escapes ONLY if that container itself escapes, so a value nested solely in local containers
    /// stays in the function (the container's own deep-free reclaims it in place). That is what lets
    /// `mark_param_writes_borrowed` borrow a param leaf in `[[p1]]` or `[s1{f1: [p1]}]` while still
    /// leaving `return [p1]` (a true escape) alone.
    ///
    /// Escape must NOT be over-approximated here: calling a value escaped when it is not leaves a
    /// caller-owned param OWNED by the callee's container, and the container's deep-free then
    /// reclaims the caller's value (double-free). Treating any struct store as an unconditional
    /// escape was exactly that bug.
    fn escaping_values(&self, func: &Function) -> HashSet<ValueId> {
        let mut escaping: HashSet<ValueId> = HashSet::new();
        // Seed with the unconditional escapes: leaving via a return or a real call.
        for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
            match ins {
                TIR::Ret(_, v) if v.ty.is_some() => {
                    escaping.insert(v.val);
                }
                TIR::CallLocalFunction(_, name, args, _, _) => {
                    self.extend_escaping_by_callee(name.as_ref(), args, &mut escaping);
                }
                TIR::CallExternFunction(_, name, args, _, _, _)
                    if !Self::is_arr_or_free_plumbing(name.as_ref()) =>
                {
                    self.extend_escaping_by_callee(name.as_ref(), args, &mut escaping);
                }
                TIR::CallFuncPtr(_, callable, args, _, _) => {
                    escaping.insert(callable.val);
                    escaping.extend(args.iter().map(|a| a.val));
                }
                _ => {}
            }
        }
        // Propagate: a value stored into a container escapes only if that container escapes.
        loop {
            let mut changed = false;
            for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
                match ins {
                    TIR::CallExternFunction(_, name, args, _, _, _)
                        if matches!(
                            name.as_ref().as_str(),
                            "toy_write_to_arr"
                                | "toy_write_to_arr_borrowed"
                        ) =>
                    {
                        if let (Some(container), Some(elem)) = (args.first(), args.get(1)) {
                            if escaping.contains(&container.val) && escaping.insert(elem.val) {
                                changed = true;
                            }
                        }
                    }
                    // The struct a literal builds is the `toy_malloc_struct` body pointer — that is
                    // what gets returned/stored, not the literal id. A literal with no body (never
                    // materialised) cannot carry its fields anywhere, so it does not escape them.
                    TIR::CreateStructLiteral(lit_id, _, args) => {
                        let escapes = self
                            .struct_body_ptr_of_literal(func, *lit_id)
                            .is_some_and(|body| escaping.contains(&body));
                        if escapes {
                            for a in args {
                                if escaping.insert(a.val) {
                                    changed = true;
                                }
                            }
                        }
                    }
                    TIR::WriteStructLiteral(_, struct_val, _, new_val) => {
                        if escaping.contains(&struct_val.val) && escaping.insert(new_val.val) {
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
            if !changed {
                break;
            }
        }
        escaping
    }

    /// Adds the args of a call to `escaping` according to the callee's escape summary: only the
    /// parameter positions the callee actually lets escape count. A wrapper like `fuzz.write_arr`
    /// escapes NEITHER param (the array is mutated in place, the element is encapsulated into it), so
    /// passing a local array as its container arg must not be treated as an escape — otherwise a
    /// param stored into that array is never borrowed and gets double-freed. Falls back to escaping
    /// all args when no summary is known (a true extern), staying conservative.
    fn extend_escaping_by_callee(
        &self,
        name: &str,
        args: &[SSAValue],
        escaping: &mut HashSet<ValueId>,
    ) {
        let escaped: Option<Vec<usize>> = self
            .cfg_functions
            .iter()
            .find(|c| *c.func.name == *name)
            .map(|c| c.parameter_escapes.clone())
            .or_else(|| {
                self.alias_detector
                    .get_external_summary(name)
                    .map(|s| s.escaped_parameters.clone())
            });
        match escaped {
            Some(positions) => {
                for i in positions {
                    if let Some(a) = args.get(i) {
                        escaping.insert(a.val);
                    }
                }
            }
            None => escaping.extend(args.iter().map(|a| a.val)),
        }
    }

    /// True for the array read/write/free builtins whose arguments are array plumbing rather than
    /// an ownership-escaping use (see `escaping_values`).
    fn is_arr_or_free_plumbing(name: &str) -> bool {
        Self::is_free_func_name(name)
            || Self::is_struct_ownership_call(name)
            || matches!(
                name,
                "toy_write_to_arr"
                    | "toy_write_to_arr_borrowed"
                    | "toy_read_from_arr"
            )
    }

    /// Routes encapsulating-wrapper calls (e.g. `fuzz.write_arr`) to a borrowed clone when the
    /// element being stored is a value read out of an array (a borrow) and the destination array is
    /// a local, non-returned temporary. The borrowed clone (see `emit_borrowed_wrapper_variants`)
    /// does a borrowed write that frees the evicted occupant, so the destination borrows the joined
    /// slot while the source array keeps deep-free ownership of every element.
    fn mark_wrapper_writes_borrowed(&self) {
        // Callees whose result is an element read out of a param array (a borrow).
        let mut reader_callees: HashSet<String> = HashSet::new();
        reader_callees.insert("toy_read_from_arr".to_string());
        // Named encapsulating wrappers -> (arr_param_idx, elem_param_idx) pairs (excludes builtins,
        // which are handled directly by mark_readback_writes_borrowed).
        let mut wrapper_pairs: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        for cfg_f in &self.cfg_functions {
            if !cfg_f.parameter_encapsulates.is_empty() {
                reader_callees.insert((*cfg_f.func.name).clone());
            }
            if !cfg_f.param_encapsulates_pairs.is_empty() {
                wrapper_pairs.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.param_encapsulates_pairs.clone(),
                );
            }
        }
        for summaries in self.alias_detector.external_modules.values() {
            for s in summaries {
                if !s.encapsulated_parameters.is_empty() {
                    reader_callees.insert(s.name.clone());
                }
                if !s.param_encapsulates_pairs.is_empty() {
                    wrapper_pairs.insert(s.name.clone(), s.param_encapsulates_pairs.clone());
                }
            }
        }
        if wrapper_pairs.is_empty() {
            return;
        }
        let mut builder = self.builder.borrow_mut();
        for func in builder.funcs.iter_mut() {
            // reader result value id -> the array value it was read out of (arg 0 of the reader).
            let reader_src: HashMap<ValueId, ValueId> = func
                .body
                .iter()
                .flat_map(|b| b.ins.iter())
                .filter_map(|ins| match ins {
                    TIR::CallExternFunction(id, name, args, _, _, _)
                    | TIR::CallLocalFunction(id, name, args, _, _)
                        if reader_callees.contains(name.as_str()) =>
                    {
                        args.first().map(|src| (*id, src.val))
                    }
                    _ => None,
                })
                .collect();
            let param_vals: HashSet<ValueId> = func.params.iter().map(|p| p.val).collect();
            let ret_vals: HashSet<ValueId> = func
                .body
                .iter()
                .filter_map(|b| match b.ins.last() {
                    Some(TIR::Ret(_, v)) if v.ty.is_some() => Some(v.val),
                    _ => None,
                })
                .collect();
            // Values read out of a struct field (`s.f`). The struct owns the field and frees it at
            // struct death / field overwrite, so storing one into an array must only borrow —
            // otherwise the array's deep-free reclaims it too (double-free against the struct).
            let struct_field_reads: HashSet<ValueId> = func
                .body
                .iter()
                .flat_map(|b| b.ins.iter())
                .filter_map(|ins| match ins {
                    TIR::ReadStructLiteral(id, _, _) => Some(*id),
                    _ => None,
                })
                .collect();
            // Blocks on a loop, and where each value is defined — used to detect a loop-carried
            // write: a value defined OUTSIDE a loop written into an array by a store INSIDE the loop
            // lands in (potentially) several slots over the iterations, so it would be owned by more
            // than one slot — a double-free at the array's deep-free. Borrow such writes.
            let loop_blocks = self
                .cfg_functions
                .iter()
                .find(|c| *c.func.name == *func.name)
                .map(|c| self.blocks_in_any_loop(c))
                .unwrap_or_default();
            let def_block: HashMap<ValueId, BlockId> = func
                .body
                .iter()
                .flat_map(|b| b.ins.iter().map(move |ins| (ins.get_id(), b.id)))
                .collect();
            // How many encapsulating wrapper-write sites store each value as their element. A value
            // owned into an array by MORE THAN ONE site would be owned by several slots at once (each
            // slot an owner), so the array's deep-free reclaims it repeatedly — a double-free (or an
            // evict-free of a value another slot still owns). Borrow every such write: a local keeps
            // its single own-free and any array only borrows it. (Distinct reads — e.g. each
            // `read_rand` — are separate value ids, so self-writebacks don't inflate this count.)
            let mut elem_write_count: HashMap<ValueId, usize> = HashMap::new();
            for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
                let (name, args) = match ins {
                    TIR::CallExternFunction(_, name, args, _, _, _)
                    | TIR::CallLocalFunction(_, name, args, _, _) => (name, args),
                    _ => continue,
                };
                if let Some(pairs) = wrapper_pairs.get(name.as_str()) {
                    for &(_, ei) in pairs {
                        if let Some(elem) = args.get(ei) {
                            *elem_write_count.entry(elem.val).or_insert(0) += 1;
                        }
                    }
                }
            }
            // (write_block, elem) sites where elem's def block strictly dominates the write block —
            // precomputed here (needs immutable func + dominator access) so the mutation loop below
            // can route without borrowing self/func.
            let mut dominance_borrow_sites: HashSet<(BlockId, ValueId)> = HashSet::new();
            if let Some(cfg_func) = self.cfg_functions.iter().find(|c| *c.func.name == *func.name)
            {
                for block in &func.body {
                    for ins in &block.ins {
                        let (name, args) = match ins {
                            TIR::CallExternFunction(_, name, args, _, _, _)
                            | TIR::CallLocalFunction(_, name, args, _, _) => (name, args),
                            _ => continue,
                        };
                        let Some(pairs) = wrapper_pairs.get(name.as_str()) else {
                            continue;
                        };
                        for &(_, ei) in pairs {
                            let Some(elem) = args.get(ei) else { continue };
                            let Some(&db) = def_block.get(&elem.val) else { continue };
                            if db != block.id
                                && self.blocks_dominated_by(cfg_func, db).contains(&block.id)
                            {
                                dominance_borrow_sites.insert((block.id, elem.val));
                            }
                        }
                    }
                }
            }
            for block in func.body.iter_mut() {
                let write_in_loop = loop_blocks.contains(&block.id);
                let block_id = block.id;
                for ins in block.ins.iter_mut() {
                    let (name, args): (&mut Box<String>, &Vec<SSAValue>) = match ins {
                        TIR::CallExternFunction(_, name, args, _, _, _)
                        | TIR::CallLocalFunction(_, name, args, _, _) => (name, args),
                        _ => continue,
                    };
                    let Some(pairs) = wrapper_pairs.get(name.as_str()) else {
                        continue;
                    };
                    let route = pairs.iter().any(|&(ai, ei)| {
                        let Some(elem) = args.get(ei) else { return false };
                        let Some(dest) = args.get(ai) else { return false };
                        // A caller-owned parameter stored as an element: the array must only borrow
                        // it (the caller still owns and frees it), whether the destination is a
                        // local, parameter, or returned array — owning it double-frees against the
                        // caller.
                        if param_vals.contains(&elem.val) {
                            return true;
                        }
                        // A struct-field value stored into an array: the struct owns it, so borrow.
                        if struct_field_reads.contains(&elem.val) {
                            return true;
                        }
                        // Stored into an array by more than one wrapper-write site: only one slot may
                        // own it, so borrow all of them (see `elem_write_count`).
                        if elem_write_count.get(&elem.val).copied().unwrap_or(0) >= 2 {
                            return true;
                        }
                        // Loop-carried write of an outer-defined value: the same value is stored into
                        // the array on every iteration, so it cannot own the slot (it would be owned
                        // by several) — borrow it and let it keep its own free.
                        if write_in_loop
                            && def_block
                                .get(&elem.val)
                                .is_some_and(|db| !loop_blocks.contains(db))
                        {
                            return true;
                        }
                        // A value defined in a block strictly dominating this write outlives the
                        // array's creation (its own binding, its own free), so a LOCAL destination
                        // only borrows it — a conditional/skipped write then can't strand it, and the
                        // array's death can't double-free it. (Never predicts branch execution.)
                        if !param_vals.contains(&dest.val)
                            && !ret_vals.contains(&dest.val)
                            && dominance_borrow_sites.contains(&(block_id, elem.val))
                        {
                            return true;
                        }
                        let Some(&src_arr) = reader_src.get(&elem.val) else {
                            return false;
                        };
                        // Self-encapsulation (read out of an array and stored back into the SAME
                        // array): the element is already owned by this array via its source slot, so
                        // the destination slot must only borrow — otherwise both slots own it and the
                        // array's deep-free reclaims it twice. This holds even when the destination is
                        // a parameter or returned array (it already owns the element), so route
                        // regardless. The dynamic-index `w == r` sub-case is resolved in
                        // `arr_write_impl` (self-same-slot ownership preservation), which is why
                        // borrowing here cannot leak.
                        if dest.val == src_arr {
                            return true;
                        }
                        // A read-out element stored into a DIFFERENT array inside a loop: the loop
                        // re-reads the same source slot every iteration and can store it into several
                        // destination slots, so an owned transfer would let the destination own it
                        // more than once — a double-free at its deep-free. The source array still
                        // physically holds (and owns) the element, so borrow here and let the source
                        // reclaim it once. Outside a loop the transfer happens at most once and
                        // `insert_transfer_disowns` moves ownership correctly, so this only applies in
                        // a loop.
                        if write_in_loop {
                            return true;
                        }
                        // Destination must be a local, non-returned array: a parameter or returned
                        // destination owns the element (it outlives this scope), so it must not
                        // borrow.
                        !param_vals.contains(&dest.val) && !ret_vals.contains(&dest.val)
                    });
                    if route {
                        *name = Box::new(format!("{}{}", name, BORROWED_WRAPPER_SUFFIX));
                    }
                }
            }
        }
    }

    /// Resolves ownership transfers that `mark_wrapper_writes_borrowed` must leave owned: an
    /// element read out of a LOCAL array and owned-written (via an encapsulating wrapper) into a
    /// parameter/returned/other array now belongs to that destination — but only the runtime knows
    /// which slot the dynamic read index took. Insert a `toy_arr_disown(src, elem)` right after
    /// the transfer so the source slot turns borrowed; the source array can then be DEEP-freed,
    /// reclaiming the unpicked elements instead of stranding them behind a shallow free
    /// (invariant 6), while the deep-free skips the transferred one (invariant 1).
    fn insert_transfer_disowns(&self) {
        let mut reader_callees: HashSet<String> = HashSet::new();
        reader_callees.insert("toy_read_from_arr".to_string());
        let mut wrapper_pairs: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        for cfg_f in &self.cfg_functions {
            if !cfg_f.parameter_encapsulates.is_empty() {
                reader_callees.insert((*cfg_f.func.name).clone());
            }
            if !cfg_f.param_encapsulates_pairs.is_empty() {
                wrapper_pairs.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.param_encapsulates_pairs.clone(),
                );
            }
        }
        for summaries in self.alias_detector.external_modules.values() {
            for s in summaries {
                if !s.encapsulated_parameters.is_empty() {
                    reader_callees.insert(s.name.clone());
                }
                if !s.param_encapsulates_pairs.is_empty() {
                    wrapper_pairs.insert(s.name.clone(), s.param_encapsulates_pairs.clone());
                }
            }
        }
        if wrapper_pairs.is_empty() {
            return;
        }
        // (function name, transfer call id, source array, transferred element)
        let mut disowns: Vec<(String, ValueId, SSAValue, SSAValue)> = vec![];
        {
            let builder = self.builder.borrow();
            for func in builder.funcs.iter() {
                // reader result id -> the source array SSA it was read out of (arg 0).
                let reader_src: HashMap<ValueId, SSAValue> = func
                    .body
                    .iter()
                    .flat_map(|b| b.ins.iter())
                    .filter_map(|ins| match ins {
                        TIR::CallExternFunction(id, name, args, _, _, _)
                        | TIR::CallLocalFunction(id, name, args, _, _)
                            if reader_callees.contains(name.as_str()) =>
                        {
                            args.first().map(|src| (*id, src.clone()))
                        }
                        _ => None,
                    })
                    .collect();
                // Eligible source arrays: local allocations AND parameter arrays. A param source
                // owns its elements on behalf of the caller; owned-transferring one of them into
                // another array (e.g. another param) would leave it owned twice and double-freed.
                // Disowning a param mutates the caller's ownership flags (arrays pass by pointer),
                // correctly moving ownership to the destination.
                let mut src_arrs: HashSet<ValueId> = func
                    .body
                    .iter()
                    .flat_map(|b| b.ins.iter())
                    .filter_map(|ins| match ins {
                        TIR::CallExternFunction(id, name, _, _, _, _)
                            if name.as_ref() == "toy_malloc_arr" =>
                        {
                            Some(*id)
                        }
                        _ => None,
                    })
                    .collect();
                src_arrs.extend(func.params.iter().map(|p| p.val));
                for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
                    let (id, name, args) = match ins {
                        TIR::CallExternFunction(id, name, args, _, _, _) => (id, name, args),
                        TIR::CallLocalFunction(id, name, args, _, _) => (id, name, args),
                        _ => continue,
                    };
                    // Only calls still on the OWNED wrapper (borrow-routed calls carry the
                    // __borrowed suffix and miss this lookup) transfer ownership.
                    let Some(pairs) = wrapper_pairs.get(name.as_str()) else {
                        continue;
                    };
                    for &(ai, ei) in pairs {
                        let (Some(dest), Some(elem)) = (args.get(ai), args.get(ei)) else {
                            continue;
                        };
                        let Some(src) = reader_src.get(&elem.val) else {
                            continue;
                        };
                        if src.val != dest.val && src_arrs.contains(&src.val) {
                            disowns.push((
                                (*func.name).clone(),
                                *id,
                                src.clone(),
                                elem.clone(),
                            ));
                        }
                    }
                }
            }
        }
        for (func_name, call_id, src, elem) in disowns {
            self.builder.borrow_mut().splice_extern_call_after(
                &func_name,
                call_id,
                "toy_arr_disown",
                vec![src, elem],
            );
        }
    }

    /// An element read out of a LOCAL array and RETURNED directly (e.g. `return fuzz.read_rand(v)`)
    /// escapes to the caller, who frees it. Without help the source array must be shallow-freed (a
    /// deep-free would double-free the escaped element), which LEAKS the array's other, non-escaped
    /// elements. Instead disown the escaped element at runtime right after the read, so the array can
    /// be deep-freed at end of life: the deep-free reclaims the survivors and skips the disowned
    /// (escaped) element, while the caller frees the returned one. Only LOCAL source arrays qualify —
    /// a parameter array's elements are caller-owned already, so the function frees nothing there.
    fn insert_return_escape_disowns(&self) {
        // Reader callee -> arg positions whose array an element is read out of (builtin + wrappers
        // whose `encapsulated_parameters` summary marks a returned element read).
        let mut elem_read: HashMap<String, Vec<usize>> = HashMap::new();
        elem_read.insert("toy_read_from_arr".to_string(), vec![0]);
        for cfg_f in &self.cfg_functions {
            if !cfg_f.parameter_encapsulates.is_empty() {
                elem_read.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.parameter_encapsulates.clone(),
                );
            }
        }
        for summaries in self.alias_detector.external_modules.values() {
            for s in summaries {
                if !s.encapsulated_parameters.is_empty() {
                    elem_read.insert(s.name.clone(), s.encapsulated_parameters.clone());
                }
            }
        }
        // (func name, read call id, source array SSA, returned element SSA)
        let mut disowns: Vec<(String, ValueId, SSAValue, SSAValue)> = vec![];
        {
            let builder = self.builder.borrow();
            for func in builder.funcs.iter() {
                let local_arrs: HashSet<ValueId> = func
                    .body
                    .iter()
                    .flat_map(|b| b.ins.iter())
                    .filter_map(|ins| match ins {
                        TIR::CallExternFunction(id, name, _, _, _, _)
                            if name.as_ref() == "toy_malloc_arr" =>
                        {
                            Some(*id)
                        }
                        _ => None,
                    })
                    .collect();
                // read result id -> source (local) array it was read out of.
                let mut reader_src: HashMap<ValueId, SSAValue> = HashMap::new();
                for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
                    let (id, name, args) = match ins {
                        TIR::CallExternFunction(id, name, args, _, _, _) => (id, name, args),
                        TIR::CallLocalFunction(id, name, args, _, _) => (id, name, args),
                        _ => continue,
                    };
                    if let Some(positions) = elem_read.get(name.as_str()) {
                        for &k in positions {
                            if let Some(src) = args.get(k) {
                                if local_arrs.contains(&src.val) {
                                    reader_src.insert(*id, src.clone());
                                }
                            }
                        }
                    }
                }
                if reader_src.is_empty() {
                    continue;
                }
                for b in func.body.iter() {
                    if let Some(TIR::Ret(_, rv)) = b.ins.last() {
                        if rv.ty.is_some() {
                            if let Some(src) = reader_src.get(&rv.val) {
                                disowns.push((
                                    (*func.name).clone(),
                                    rv.val,
                                    src.clone(),
                                    rv.clone(),
                                ));
                            }
                        }
                    }
                }
            }
        }
        for (func_name, read_id, src, elem) in disowns {
            self.builder.borrow_mut().splice_extern_call_after(
                &func_name,
                read_id,
                "toy_arr_disown",
                vec![src, elem],
            );
        }
    }

    /// The escaping counterpart of `mark_struct_field_writes_borrowed`: when a struct-field read is
    /// owned-written into an array that ESCAPES, the destination must own the value, so the struct
    /// has to disown that field. Splices `toy_struct_set_owned(struct, idx, 0)` after the write; the
    /// struct's `toy_struct_free_field_if_owned` then skips the transferred field (invariant 1 — it
    /// escaped) while still reclaiming its other owned fields (invariant 6). Per-field and O(1): no
    /// scan, and nothing extra runs for a struct whose fields are never transferred out.
    fn insert_struct_field_transfer_disowns(&self) {
        // (function name, write id, struct body, field index)
        let mut disowns: Vec<(String, ValueId, SSAValue, u64)> = vec![];
        {
            let builder = self.builder.borrow();
            for func in builder.funcs.iter() {
                // field read result id -> (struct it was read out of, field index)
                let field_reads: HashMap<ValueId, (SSAValue, u64)> = func
                    .body
                    .iter()
                    .flat_map(|b| b.ins.iter())
                    .filter_map(|ins| match ins {
                        TIR::ReadStructLiteral(id, struct_val, idx) => {
                            Some((*id, (struct_val.clone(), *idx)))
                        }
                        _ => None,
                    })
                    .collect();
                if field_reads.is_empty() {
                    continue;
                }
                let escaping = self.escaping_values(func);
                for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
                    let TIR::CallExternFunction(id, name, params, _, _, _) = ins else {
                        continue;
                    };
                    // Only writes still on the OWNED builtin transfer ownership; the borrow pass has
                    // already rebranded the non-escaping ones to `_borrowed`.
                    if name.as_ref() != "toy_write_to_arr" {
                        continue;
                    }
                    let Some((struct_val, field_idx)) =
                        params.get(1).and_then(|p| field_reads.get(&p.val))
                    else {
                        continue;
                    };
                    let Some(dest) = params.first() else { continue };
                    if !escaping.contains(&dest.val) {
                        continue;
                    }
                    disowns.push((
                        (*func.name).clone(),
                        *id,
                        struct_val.clone(),
                        *field_idx,
                    ));
                }
            }
        }
        let mut builder = self.builder.borrow_mut();
        for (fname, write_id, struct_val, field_idx) in disowns {
            builder.splice_owned_call_after(
                &fname,
                write_id,
                "toy_struct_set_owned",
                vec![
                    OwnedCallArg::Val(struct_val),
                    OwnedCallArg::Const(field_idx as i64),
                    OwnedCallArg::Const(0),
                ],
            );
        }
    }

    /// For every encapsulating wrapper defined in this module (non-empty `param_encapsulates_pairs`),
    /// append a borrowed clone whose *encapsulating* owned write (param elem stored into param arr)
    /// becomes the (evict-freeing) `_borrowed` variant. Callers route to it via
    /// `mark_wrapper_writes_borrowed` so a value borrowed out of one array can be stored into another
    /// without the destination claiming ownership. Only the param→param store is rewritten, so any
    /// incidental array-literal construction inside the wrapper keeps its normal owned writes.
    fn emit_borrowed_wrapper_variants(&self, funcs: &mut Vec<Function>) {
        let wrapper_names: HashSet<String> = self
            .cfg_functions
            .iter()
            .filter(|f| !f.param_encapsulates_pairs.is_empty())
            .map(|f| (*f.func.name).clone())
            .collect();
        let mut clones: Vec<Function> = vec![];
        for f in funcs.iter() {
            if !wrapper_names.contains(f.name.as_ref()) {
                continue;
            }
            let param_vals: HashSet<ValueId> = f.params.iter().map(|p| p.val).collect();
            let mut clone = f.clone();
            clone.name = Box::new(format!("{}{}", f.name, BORROWED_WRAPPER_SUFFIX));
            for ins in clone.body.iter_mut().flat_map(|b| b.ins.iter_mut()) {
                if let TIR::CallExternFunction(_, name, args, _, _, _) = ins {
                    let store_of_params = args.get(0).is_some_and(|a| param_vals.contains(&a.val))
                        && args.get(1).is_some_and(|e| param_vals.contains(&e.val));
                    if !store_of_params {
                        continue;
                    }
                    match name.as_str() {
                        "toy_write_to_arr" => {
                            *name = Box::new("toy_write_to_arr_borrowed".to_string())
                        }
                        _ => {}
                    }
                }
            }
            clones.push(clone);
        }
        funcs.extend(clones);
    }

    /// (callee name -> (array_param_idx, elem_param_idx) pairs) for every function/summary that
    /// encapsulates one parameter (an element) into another (an array) — e.g. `fuzz.write_arr`.
    fn encapsulating_wrapper_pairs(&self) -> HashMap<String, Vec<(usize, usize)>> {
        let mut wrapper_pairs: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        for cfg_f in &self.cfg_functions {
            if !cfg_f.param_encapsulates_pairs.is_empty() {
                wrapper_pairs.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.param_encapsulates_pairs.clone(),
                );
            }
        }
        for summaries in self.alias_detector.external_modules.values() {
            for s in summaries {
                if !s.param_encapsulates_pairs.is_empty() {
                    wrapper_pairs.insert(s.name.clone(), s.param_encapsulates_pairs.clone());
                }
            }
        }
        wrapper_pairs
    }

    /// True when this allocation is encapsulated into a LOCAL (non-param, non-returned) array only
    /// at sites whose block is strictly dominated by the allocation's own defining block — i.e. it
    /// is a named value that outlives the array's creation. By the borrow model the array only
    /// borrows it (a conditional/skipped write can't strand it, the array's deep-free can't
    /// double-free it), so it keeps its own free. Covers both direct array-literal/`arr[i]=` writes
    /// and encapsulating-wrapper writes (`fuzz.write_arr`). Never predicts branch execution.
    fn array_write_dominated_by_def(&self, alloc: &HeapAllocation) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *alloc.function) else {
            return false;
        };
        let mut value_ids: HashSet<ValueId> = HashSet::new();
        value_ids.insert(alloc.alloc_ins.val);
        for (f, _, v) in &alloc.aliases {
            if *f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        for (f, _, v) in &alloc.refs {
            if **f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        let param_vals: HashSet<ValueId> = func.params.iter().map(|p| p.val).collect();
        let ret_vals: HashSet<ValueId> = func
            .body
            .iter()
            .filter_map(|b| match b.ins.last() {
                Some(TIR::Ret(_, v)) if v.ty.is_some() => Some(v.val),
                _ => None,
            })
            .collect();
        let is_local = |dest: ValueId| !param_vals.contains(&dest) && !ret_vals.contains(&dest);
        let wrapper_pairs = self.encapsulating_wrapper_pairs();
        for block in &func.body {
            for ins in &block.ins {
                match ins {
                    // Direct write: `arr[i] = v` / array literal element.
                    TIR::CallExternFunction(_, name, args, _, _, _)
                        if name.as_ref() == "toy_write_to_arr" =>
                    {
                        let Some(elem) = args.get(1) else { continue };
                        let Some(dest) = args.first() else { continue };
                        if value_ids.contains(&elem.val)
                            && is_local(dest.val)
                            && self.value_defined_in_dominating_block(func, elem.val, block.id)
                        {
                            return true;
                        }
                    }
                    // Encapsulating-wrapper write: `fuzz.write_arr(dest, v)`.
                    TIR::CallExternFunction(_, name, args, _, _, _)
                    | TIR::CallLocalFunction(_, name, args, _, _) => {
                        let Some(pairs) = wrapper_pairs.get(name.as_str()) else {
                            continue;
                        };
                        for &(ai, ei) in pairs {
                            let (Some(dest), Some(elem)) = (args.get(ai), args.get(ei)) else {
                                continue;
                            };
                            if value_ids.contains(&elem.val)
                                && is_local(dest.val)
                                && self.value_defined_in_dominating_block(
                                    func, elem.val, block.id,
                                )
                            {
                                return true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        false
    }

    fn allocation_read_out_and_used_later(&self, alloc: &HeapAllocation) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *alloc.function) else {
            return false;
        };
        let Some(cfg_func) = self.cfg_functions.iter().find(|f| f.func.name == func.name) else {
            return false;
        };
        let arrays: HashSet<ValueId> = alloc
            .encapsulators
            .iter()
            .filter(|(f, _, _)| *f == *alloc.function)
            .map(|(_, _, v)| *v)
            .collect();
        let held = self.values_read_out_of(func, &arrays);
        if held.is_empty()
            || self.stored_through_wrapper(func, alloc)
            || self.any_value_changes_owner(func, &held)
            || !self.uses_end_before_scope_of(func, cfg_func, alloc.block, &arrays)
            || self.allocation_escapes(alloc) != EscapeType::DoesNotEscape
        {
            return false;
        }
        held.iter()
            .any(|v| self.used_after_possible_write(func, cfg_func, *v, &held))
    }

    /// Values read out of `arrays`, everything read out of or merged from those values, and structs
    /// holding them.
    fn values_read_out_of(&self, func: &Function, arrays: &HashSet<ValueId>) -> HashSet<ValueId> {
        let mut held: HashSet<ValueId> = HashSet::new();
        loop {
            let before = held.len();
            for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
                match ins {
                    TIR::CallExternFunction(id, name, args, _, _, _)
                        if name.as_str() == "toy_malloc_struct" =>
                    {
                        if args.iter().any(|a| held.contains(&a.val)) {
                            held.insert(*id);
                        }
                    }
                    TIR::CallExternFunction(id, _, args, _, _, _)
                    | TIR::CallLocalFunction(id, _, args, _, _) => {
                        if self.value_is_array_element_read(func, *id)
                            && args
                                .iter()
                                .any(|a| arrays.contains(&a.val) || held.contains(&a.val))
                        {
                            held.insert(*id);
                        }
                    }
                    TIR::Phi(_, _, _)
                    | TIR::ReadStructLiteral(_, _, _)
                    | TIR::CreateStructLiteral(_, _, _) => {
                        if self.instruction_uses_any_value(ins, &held) {
                            held.insert(ins.get_id());
                        }
                    }
                    TIR::WriteStructLiteral(_, s, _, v) if held.contains(&v.val) => {
                        held.insert(s.val);
                    }
                    _ => {}
                }
            }
            if held.len() == before {
                return held;
            }
        }
    }

    /// `mark_array_writes_borrowed` only rebrands direct writes, so a value stored through a wrapper
    /// (e.g. fuzz.write_arr) would stay owned by its slot.
    fn stored_through_wrapper(&self, func: &Function, alloc: &HeapAllocation) -> bool {
        let wrapper_pairs = self.encapsulating_wrapper_pairs();
        let values = self.allocation_protected_values_in_function(alloc, func.name.as_ref());
        func.body.iter().flat_map(|b| b.ins.iter()).any(|ins| {
            let (TIR::CallExternFunction(_, name, args, _, _, _)
            | TIR::CallLocalFunction(_, name, args, _, _)) = ins
            else {
                return false;
            };
            wrapper_pairs.get(name.as_str()).is_some_and(|pairs| {
                pairs
                    .iter()
                    .any(|(_, e)| args.get(*e).is_some_and(|a| values.contains(&a.val)))
            })
        })
    }

    /// True when one of `values` is returned, disowned by its array, or stored in a container that
    /// leaves the function. Whoever receives it frees it.
    fn any_value_changes_owner(&self, func: &Function, values: &HashSet<ValueId>) -> bool {
        let mut escaping: HashSet<ValueId> = func.params.iter().map(|p| p.val).collect();
        for block in &func.body {
            if let Some(TIR::Ret(_, v)) = block.ins.last() {
                if v.ty.is_some() {
                    escaping.insert(v.val);
                }
            }
        }
        if values.iter().any(|v| escaping.contains(v)) {
            return true;
        }
        func.body.iter().flat_map(|b| b.ins.iter()).any(|ins| match ins {
            TIR::CallExternFunction(_, name, args, _, _, _) => {
                let takes_element = args.get(1).is_some_and(|a| values.contains(&a.val));
                match name.as_str() {
                    "toy_arr_disown" => takes_element,
                    "toy_write_to_arr" | "toy_write_to_arr_borrowed" => {
                        takes_element && args.first().is_some_and(|a| escaping.contains(&a.val))
                    }
                    _ => false,
                }
            }
            TIR::WriteStructLiteral(_, s, _, v) => {
                values.contains(&v.val) && escaping.contains(&s.val)
            }
            _ => false,
        })
    }

    /// True when no use of `values` can run after the scope of `origin` ends, where a value created
    /// in `origin` is freed.
    fn uses_end_before_scope_of(
        &self,
        func: &Function,
        cfg_func: &CFGFunction,
        origin: BlockId,
        values: &HashSet<ValueId>,
    ) -> bool {
        let dominated = self.blocks_dominated_by(cfg_func, origin);
        let made_in_origin = |v: &ValueId| {
            func.body
                .iter()
                .any(|b| b.id == origin && b.ins.iter().any(|i| i.get_id() == *v))
        };
        if self.blocks_in_any_loop(cfg_func).contains(&origin)
            && !values.iter().all(made_in_origin)
        {
            return false;
        }
        let mut reachable: HashSet<BlockId> = HashSet::new();
        let mut queue: VecDeque<BlockId> = VecDeque::from([origin]);
        while let Some(id) = queue.pop_front() {
            if !reachable.insert(id) {
                continue;
            }
            if let Some(block) = cfg_func.cfg_blocks.iter().find(|b| b.block == id) {
                queue.extend(block.possible_output_blocks.iter().copied());
            }
        }
        func.body
            .iter()
            .filter(|b| reachable.contains(&b.id) && !dominated.contains(&b.id))
            .flat_map(|b| b.ins.iter())
            .all(|ins| !self.instruction_uses_any_value(ins, values))
    }

    /// True when some path from the definition of `read` passes a call that may write to an array
    /// and then uses one of `held`. Storing `read` in a slot counts: the slot outlives the read.
    fn used_after_possible_write(
        &self,
        func: &Function,
        cfg_func: &CFGFunction,
        read: ValueId,
        held: &HashSet<ValueId>,
    ) -> bool {
        let is_write = |ins: &TIR| match ins {
            TIR::CallExternFunction(_, name, _, _, _, _) => {
                name.starts_with("toy_write_to_arr") || !name.starts_with("toy_")
            }
            TIR::CallLocalFunction(_, _, _, _, _) | TIR::CallFuncPtr(_, _, _, _, _) => true,
            _ => false,
        };
        let Some((block, idx)) = func.body.iter().find_map(|b| {
            b.ins
                .iter()
                .position(|i| i.get_id() == read)
                .map(|idx| (b.id, idx))
        }) else {
            return false;
        };
        let mut visited: HashSet<(BlockId, bool)> = HashSet::new();
        let mut queue: VecDeque<(BlockId, usize, bool)> = VecDeque::from([(block, idx + 1, false)]);
        while let Some((id, start, mut written)) = queue.pop_front() {
            let Some(body) = func.body.iter().find(|b| b.id == id) else {
                continue;
            };
            let mut redefined = false;
            for ins in body.ins.iter().skip(start) {
                if ins.get_id() == read {
                    redefined = true;
                    break;
                }
                written |= is_write(ins);
                if written && self.instruction_uses_any_value(ins, held) {
                    return true;
                }
            }
            if redefined {
                continue;
            }
            if let Some(cfg_block) = cfg_func.cfg_blocks.iter().find(|b| b.block == id) {
                for next in &cfg_block.possible_output_blocks {
                    if visited.insert((*next, written)) {
                        queue.push_back((*next, 0, written));
                    }
                }
            }
        }
        false
    }

    /// True when this allocation is an owned heap field of a struct (either an initial field of a
    /// struct literal or a value written into a field via `p.f = x`). Such a value is reclaimed by
    /// the struct's eviction free (when the field is overwritten) and its owned-field deep-free (the
    /// surviving value at struct death) — never by a per-value free here, which would double-free.
    fn allocation_written_into_struct_field(&self, alloc: &HeapAllocation) -> bool {
        // Struct-typed field values (nested structs) are not yet deep-freed at struct death, so keep
        // them on the normal pipeline (freed as their own allocation) rather than suppressing here.
        // Their malloc allocation's own free already reclaims the struct AND its owned array/str
        // fields; the overwrite's eviction free (a ReadStructLiteral) is redundant for a nested
        // struct and is suppressed in `process_allocation` instead (it would double-free).
        if matches!(alloc.alloc_ins.ty, Some(TirType::StructInterface(_))) {
            return false;
        }
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *alloc.function) else {
            return false;
        };
        let mut value_ids: HashSet<ValueId> = HashSet::new();
        value_ids.insert(alloc.alloc_ins.val);
        for (f, _, v) in &alloc.aliases {
            if *f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        for (f, _, v) in &alloc.refs {
            if **f == *alloc.function {
                value_ids.insert(*v);
            }
        }
        // We never predict which branch runs (that is undecidable). Ownership is decided by
        // dominance instead: a value defined in a block dominating the write outlives the struct's
        // construction, so the struct only BORROWS it (`write_value_owned_by_struct` /
        // `borrowed_struct_literal_fields` return borrowed) and the value keeps its own free — a
        // conditional/skipped encapsulation then can't strand it, and the struct's death can't
        // double-free it.
        func.body.iter().any(|b| {
            b.ins.iter().any(|ins| match ins {
                // `p.f = x`: owned by the struct only when the write is not a borrow.
                TIR::WriteStructLiteral(_, struct_ssa, _, new_val) => {
                    value_ids.contains(&new_val.val)
                        && self.write_value_owned_by_struct(
                            func,
                            b.id,
                            struct_ssa.val,
                            new_val.val,
                        )
                }
                // `P{ f: x }`: a struct literal field becomes a heap field via toy_malloc_struct.
                // Borrowed fields don't transfer ownership: the value keeps its own free.
                TIR::CreateStructLiteral(_, _, fields) => {
                    let borrowed = self.borrowed_struct_literal_fields(func, ins.get_id());
                    fields
                        .iter()
                        .enumerate()
                        .any(|(i, fld)| value_ids.contains(&fld.val) && !borrowed.contains(&i))
                }
                _ => false,
            })
        })
    }

    /// Field indices of a struct literal that the struct only *borrows*: the field value is
    /// defined in an outer block (one that strictly dominates the struct's block), so by
    /// invariant 5 the value outlives the struct — owning it would deep-free it at struct death,
    /// which is too early and happens only on the paths that create the struct (leak on the
    /// others, UAF on later use). An escaping struct borrows nothing: its fields must survive
    /// for the caller.
    fn borrowed_struct_literal_fields(
        &self,
        func: &Function,
        struct_lit_val: ValueId,
    ) -> HashSet<usize> {
        let Some((struct_block, fields)) = func.body.iter().find_map(|b| {
            b.ins.iter().find_map(|ins| match ins {
                TIR::CreateStructLiteral(id, _, args) if *id == struct_lit_val => {
                    Some((b.id, args.clone()))
                }
                _ => None,
            })
        }) else {
            return HashSet::new();
        };
        let Some(struct_val) =
            func.body
                .iter()
                .flat_map(|b| b.ins.iter())
                .find_map(|ins| match ins {
                    TIR::CallExternFunction(id, name, args, _, _, _)
                        if name.as_ref() == "toy_malloc_struct"
                            && args.get(1).map(|a| a.val) == Some(struct_lit_val) =>
                    {
                        Some(*id)
                    }
                    _ => None,
                })
        else {
            return HashSet::new();
        };
        // A struct nested only in LOCAL, non-escaping containers (another local struct/array) does
        // not escape the function — the enclosing container's deep-free reclaims it in place — so
        // the outer-dominating field borrow below still applies. Only a genuinely escaping struct
        // (returned / passed out / stored into an escaping container) keeps its fields owned.
        let struct_escapes = self.value_escapes_function(func, struct_val, &mut HashSet::new());
        let mut borrowed = HashSet::new();
        // A field initialized from an array-element read (e.g. `s{ f: arr[0] }` or
        // `s{ f: fuzz.read_rand(arr) }`) points into the SOURCE array's memory. That array owns the
        // element via its slot and reclaims it on its own deep-free, so the struct must borrow the
        // field — whether or not the struct itself escapes (into a local array, a return, etc.).
        // Owning it double-frees the element against the source array (invariant 4). This is checked
        // before the escape gate below because the source array, not the struct, is the owner.
        let param_vals: HashSet<ValueId> = func.params.iter().map(|p| p.val).collect();
        for (idx, arg) in fields.iter().enumerate() {
            // A field initialized from an array-element read, or from a caller-owned PARAMETER, is
            // owned by that source (the array / the caller), never by the struct — borrow it whether
            // or not the struct escapes, or overwriting/dropping the struct double-frees it.
            // EXCEPTION: an element read out of an OPAQUE-extern array (FFI, e.g. toy_fs_read_dir)
            // has no other owner — such arrays never free their elements — so the struct owns it.
            let read_from_managed_array = self.value_is_array_element_read(func, arg.val)
                && !self.element_read_from_opaque_extern_array(func, arg.val);
            if read_from_managed_array || param_vals.contains(&arg.val) {
                borrowed.insert(idx);
            }
        }
        // A field value defined OUTSIDE a loop that contains the struct's creation is loop-carried:
        // the struct literal is built once per iteration and every instance would own that same
        // value, so a per-instance free (struct death / eviction, incl. when the struct lives inside
        // a local array freed each iteration) double-frees it. Borrow it regardless of whether the
        // struct escapes — the value keeps its single own-free. (A value defined INSIDE the loop is
        // fresh each iteration, so it stays owned.)
        if let Some(cfg_func) = self.cfg_functions.iter().find(|f| *f.func.name == *func.name) {
            let loop_blocks = self.blocks_in_any_loop(cfg_func);
            if loop_blocks.contains(&struct_block) {
                for (idx, arg) in fields.iter().enumerate() {
                    if borrowed.contains(&idx) {
                        continue;
                    }
                    let def_block = func
                        .body
                        .iter()
                        .find(|b| b.ins.iter().any(|ins| ins.get_id() == arg.val))
                        .map(|b| b.id);
                    if def_block.is_some_and(|db| !loop_blocks.contains(&db)) {
                        borrowed.insert(idx);
                    }
                }
            }
        }
        // The remaining borrows only apply when the struct does NOT escape: an escaping struct
        // must keep those fields alive for whoever it escapes to — EXCEPT a value shared across
        // multiple escaping literals (bug 55: `return [s1{f1: v1}, s1{f1: v1}]`), where every
        // owner would free it at its own death (invariant 4). Exactly one slot owns it: the LAST
        // escaping slot in program order; every earlier one borrows. The value still gets exactly
        // one free — at the last encapsulator's death, after the others are already gone.
        if struct_escapes {
            for (idx, arg) in fields.iter().enumerate() {
                if !borrowed.contains(&idx)
                    && self.later_escaping_slot_encapsulates(func, struct_lit_val, idx, arg.val)
                {
                    borrowed.insert(idx);
                }
            }
            return borrowed;
        }
        // A value encapsulated MORE THAN ONCE across the function's struct literals has its own
        // binding — an anonymous in-place literal has exactly one container by construction. It
        // cannot be freed until every encapsulator dies (invariant 3), so no single struct may own
        // it: each borrows, and the value keeps its one own-free after the encapsulators are freed.
        // Owning it in each would free it once per struct death (invariant 4).
        let mut encap_counts: HashMap<ValueId, usize> = HashMap::new();
        for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
            if let TIR::CreateStructLiteral(_, _, args) = ins {
                for a in args {
                    *encap_counts.entry(a.val).or_insert(0) += 1;
                }
            }
        }
        for (idx, arg) in fields.iter().enumerate() {
            if !borrowed.contains(&idx) && encap_counts.get(&arg.val).copied().unwrap_or(0) >= 2 {
                borrowed.insert(idx);
            }
        }
        let Some(cfg_func) = self
            .cfg_functions
            .iter()
            .find(|f| *f.func.name == *func.name)
        else {
            return borrowed;
        };
        for (idx, arg) in fields.iter().enumerate() {
            if borrowed.contains(&idx) {
                continue;
            }
            let def_block = func
                .body
                .iter()
                .find(|b| b.ins.iter().any(|ins| ins.get_id() == arg.val))
                .map(|b| b.id);
            let Some(def_block) = def_block else { continue };
            if def_block != struct_block
                && self
                    .blocks_dominated_by(cfg_func, def_block)
                    .contains(&struct_block)
            {
                borrowed.insert(idx);
            }
        }
        borrowed
    }

    /// True when a struct-literal field slot strictly AFTER (`lit_val`, `field_idx`) in program
    /// order — a later field of the same literal, or any slot of a later literal whose struct also
    /// escapes — holds the same `value`. Picks the single owner of a value shared across escaping
    /// struct literals: the last such slot owns it, every earlier one borrows. Local literals never
    /// compete — they always borrow shared values via the encapsulation-count rule.
    fn later_escaping_slot_encapsulates(
        &self,
        func: &Function,
        lit_val: ValueId,
        field_idx: usize,
        value: ValueId,
    ) -> bool {
        let mut past_current = false;
        for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
            let TIR::CreateStructLiteral(id, _, args) = ins else { continue };
            for (i, a) in args.iter().enumerate() {
                if *id == lit_val && i == field_idx {
                    past_current = true;
                    continue;
                }
                if past_current && a.val == value {
                    if let Some(body) = self.struct_body_ptr_of_literal(func, *id) {
                        if self.value_escapes_function(func, body, &mut HashSet::new()) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Conservative single-level escape check for an array SSA value. True when the array is
    /// returned, passed to a local or non-plumbing extern call, stored as an element into another
    /// array, placed in a struct literal / written into a struct field, handed to a func-ptr call,
    /// or phi'd. Array read/write/free/malloc plumbing that only borrows the array via `args[0]`
    /// (see the arms below) does not let it escape. Used so a struct stored only into a LOCAL
    /// non-escaping array is not misclassified as escaping.
    /// The heap struct body pointer (`toy_malloc_struct` result) built from struct-literal `lit_id`,
    /// if any. Lets escape analysis walk from a nested struct literal to its enclosing struct.
    fn struct_body_ptr_of_literal(&self, func: &Function, lit_id: ValueId) -> Option<ValueId> {
        func.body.iter().flat_map(|b| b.ins.iter()).find_map(|ins| match ins {
            TIR::CallExternFunction(id, name, args, _, _, _)
                if name.as_ref() == "toy_malloc_struct"
                    && args.get(1).map(|a| a.val) == Some(lit_id) =>
            {
                Some(*id)
            }
            _ => None,
        })
    }

    /// Transitive escape: does `val` (a heap array or struct pointer) outlive the function? It
    /// escapes if returned, passed to a local/extern (non-plumbing) call or func-ptr, or phi'd.
    /// Being stored into a container (array element / struct field) escapes ONLY if that container
    /// itself escapes — a value nested solely in local, non-escaping containers stays in the
    /// function (the container's own deep-free reclaims it in place). `visiting` breaks cycles.
    fn value_escapes_function(
        &self,
        func: &Function,
        val: ValueId,
        visiting: &mut HashSet<ValueId>,
    ) -> bool {
        if !visiting.insert(val) {
            return false;
        }
        let mut escapes = false;
        'scan: for b in &func.body {
            for ins in &b.ins {
                match ins {
                    TIR::Ret(_, v) => {
                        if v.ty.is_some() && v.val == val {
                            escapes = true;
                            break 'scan;
                        }
                    }
                    TIR::CallLocalFunction(_, _, args, _, _) => {
                        if args.iter().any(|a| a.val == val) {
                            escapes = true;
                            break 'scan;
                        }
                    }
                    TIR::CallFuncPtr(_, callable, args, _, _) => {
                        if callable.val == val || args.iter().any(|a| a.val == val) {
                            escapes = true;
                            break 'scan;
                        }
                    }
                    TIR::CallExternFunction(_, name, args, _, _, _) => {
                        let n = name.as_str();
                        if Self::is_free_func_name(n) || Self::is_struct_ownership_call(n) {
                            continue;
                        }
                        match n {
                            // Reading from / allocating: borrows, does not escape.
                            "toy_read_from_arr" | "toy_malloc_arr" | "toy_malloc"
                            | "toy_malloc_struct" => {}
                            // Array write: the destination (`args[0]`) borrows the array; being
                            // STORED as an element (`args[1..]`) escapes iff that destination array
                            // itself escapes.
                            "toy_write_to_arr" | "toy_write_to_arr_borrowed" => {
                                if args.iter().skip(1).any(|a| a.val == val) {
                                    if let Some(arr) = args.first() {
                                        if self.value_escapes_function(func, arr.val, visiting) {
                                            escapes = true;
                                            break 'scan;
                                        }
                                    }
                                }
                            }
                            _ => {
                                if args.iter().any(|a| a.val == val) {
                                    escapes = true;
                                    break 'scan;
                                }
                            }
                        }
                    }
                    TIR::CreateStructLiteral(lit_id, _, args) => {
                        if args.iter().any(|a| a.val == val) {
                            // `val` is a field of this struct literal: it escapes iff the struct
                            // built from the literal escapes.
                            match self.struct_body_ptr_of_literal(func, *lit_id) {
                                Some(outer) => {
                                    if self.value_escapes_function(func, outer, visiting) {
                                        escapes = true;
                                        break 'scan;
                                    }
                                }
                                None => {
                                    escapes = true;
                                    break 'scan;
                                }
                            }
                        }
                    }
                    TIR::WriteStructLiteral(_, struct_ssa, _, new_val) => {
                        if new_val.val == val
                            && self.value_escapes_function(func, struct_ssa.val, visiting)
                        {
                            escapes = true;
                            break 'scan;
                        }
                    }
                    TIR::Phi(_, _, vals) => {
                        if vals.iter().any(|v| v.val == val) {
                            escapes = true;
                            break 'scan;
                        }
                    }
                    _ => {}
                }
            }
        }
        visiting.remove(&val);
        escapes
    }

    /// Blocks reachable from entry by walking the CFG, assuming EVERY branch can run: both
    /// `JumpCond` targets are followed. Whether a guard holds at runtime is undecidable, and any
    /// attempt to predict it desyncs CTLA from codegen (which emits both arms), so a "dead" branch
    /// that actually runs would leak / double-free. Only structurally unreachable blocks (no path
    /// from entry) are excluded — codegen can't execute those either, so the two cannot disagree.
    /// Ownership is decided by dominance/escape instead (see `value_defined_in_dominating_block`).
    fn reachable_blocks(&self, func: &Function) -> HashSet<BlockId> {
        let mut reachable: HashSet<BlockId> = HashSet::new();
        let Some(entry) = func.body.first().map(|b| b.id) else {
            return reachable;
        };
        let mut queue: VecDeque<BlockId> = VecDeque::new();
        reachable.insert(entry);
        queue.push_back(entry);
        while let Some(bid) = queue.pop_front() {
            let Some(block) = func.body.iter().find(|b| b.id == bid) else {
                continue;
            };
            let succs: Vec<BlockId> = match block.ins.last() {
                Some(TIR::JumpCond(_, _, t, f)) => vec![*t, *f],
                Some(TIR::JumpBlockUnCond(_, t)) => vec![*t],
                _ => vec![],
            };
            for s in succs {
                if reachable.insert(s) {
                    queue.push_back(s);
                }
            }
        }
        reachable
    }

    /// True when an element of this (local) array escapes the function — either a parameter value
    /// is stored into the array, or an element read out of the array flows into a parameter array.
    /// In both cases the element is shared with the caller, so the array must be shallow-freed (the
    /// caller reclaims the shared element); a deep-free here would double-free it.
    fn array_elements_escape(&self, array_alloc: &HeapAllocation) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *array_alloc.function) else {
            return false;
        };
        // Only structurally reachable instructions can share an element with the caller. Branch
        // guards are never predicted, so a conditional share still counts here — erring toward
        // "shared" is the safe direction (a shallow free, never a double-free).
        let reachable = self.reachable_blocks(func);
        let mut arr_ids: HashSet<ValueId> = HashSet::new();
        arr_ids.insert(array_alloc.alloc_ins.val);
        for (f, _, v) in &array_alloc.refs {
            if **f == *array_alloc.function {
                arr_ids.insert(*v);
            }
        }
        for (f, _, v) in &array_alloc.aliases {
            if *f == *array_alloc.function {
                arr_ids.insert(*v);
            }
        }
        let param_ids: HashSet<ValueId> = func.params.iter().map(|p| p.val).collect();

        // callee_name -> encapsulates pairs (arr_arg_idx, elem_arg_idx), and -> params the callee
        // returns an alias of (a read). Wrappers (fuzz.write_arr / read_rand) carry these summaries.
        // Only OWNED writes count as the element escaping into the destination's ownership. A
        // borrowed write (the destination only references the element) leaves ownership with the
        // source, so it must not drive Pattern 1/2 here — exclude the `_borrowed` variants.
        let mut enc_pairs: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        enc_pairs.insert("toy_write_to_arr".to_string(), vec![(0, 1)]);
        // callee_name -> params whose array element is read out and returned. An element read
        // out of an array is encapsulated by that array (not an alias of it), so this uses the
        // encapsulation summary, not the whole-value alias summary. toy_read_from_arr is the
        // builtin base case (returns an element of arg 0).
        let mut elem_read: HashMap<String, Vec<usize>> = HashMap::new();
        elem_read.insert("toy_read_from_arr".to_string(), vec![0]);
        for cfg_f in &self.cfg_functions {
            if !cfg_f.param_encapsulates_pairs.is_empty() {
                enc_pairs.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.param_encapsulates_pairs.clone(),
                );
            }
            if !cfg_f.parameter_encapsulates.is_empty() {
                elem_read.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.parameter_encapsulates.clone(),
                );
            }
        }
        for summaries in self.alias_detector.external_modules.values() {
            for s in summaries {
                if !s.param_encapsulates_pairs.is_empty() {
                    enc_pairs.insert(s.name.clone(), s.param_encapsulates_pairs.clone());
                }
                if !s.encapsulated_parameters.is_empty() {
                    elem_read.insert(s.name.clone(), s.encapsulated_parameters.clone());
                }
            }
        }
        let call_args = |ins: &TIR| -> Option<(String, Vec<ValueId>)> {
            match ins {
                TIR::CallExternFunction(_, name, params, _, _, _) => {
                    Some(((**name).clone(), params.iter().map(|p| p.val).collect()))
                }
                TIR::CallLocalFunction(_, name, params, _, _) => {
                    Some(((**name).clone(), params.iter().map(|p| p.val).collect()))
                }
                _ => None,
            }
        };
        // Values read out of this array (an element encapsulated by it).
        let mut read_out: HashSet<ValueId> = HashSet::new();
        for ins in func
            .body
            .iter()
            .filter(|b| reachable.contains(&b.id))
            .flat_map(|b| b.ins.iter())
        {
            if let Some((name, args)) = call_args(ins) {
                if let Some(ap) = elem_read.get(&name) {
                    if ap
                        .iter()
                        .any(|&k| args.get(k).is_some_and(|a| arr_ids.contains(a)))
                    {
                        read_out.insert(ins.get_id());
                    }
                }
            }
        }
        // Transfers already resolved by an inserted `toy_arr_disown(src, elem)` (see
        // `insert_transfer_disowns` / `insert_return_escape_disowns`): the source slot turns borrowed
        // at runtime, so the deep-free skips the transferred element — no shallow free needed.
        let mut disowned_elems: HashSet<ValueId> = HashSet::new();
        for ins in func
            .body
            .iter()
            .filter(|b| reachable.contains(&b.id))
            .flat_map(|b| b.ins.iter())
        {
            if let TIR::CallExternFunction(_, name, params, _, _, _) = ins {
                if name.as_ref() == "toy_arr_disown"
                    && params.first().is_some_and(|a| arr_ids.contains(&a.val))
                {
                    if let Some(e) = params.get(1) {
                        disowned_elems.insert(e.val);
                    }
                }
            }
        }
        // A read-out element RETURNED directly escapes to the caller (e.g. `return read_rand(b)`).
        // Left alone the array must shallow-free — a deep-free would reclaim the element the caller
        // now owns (double-free at the return site). But if the returned element has been disowned,
        // the deep-free skips exactly that element and still reclaims the array's other (surviving)
        // elements, so shallow-free is neither needed nor correct (it would leak the survivors).
        for b in func.body.iter().filter(|b| reachable.contains(&b.id)) {
            if let Some(TIR::Ret(_, rv)) = b.ins.last() {
                if rv.ty.is_some()
                    && read_out.contains(&rv.val)
                    && !disowned_elems.contains(&rv.val)
                {
                    return true;
                }
            }
        }
        for ins in func
            .body
            .iter()
            .filter(|b| reachable.contains(&b.id))
            .flat_map(|b| b.ins.iter())
        {
            if let Some((name, args)) = call_args(ins) {
                if let Some(pairs) = enc_pairs.get(&name) {
                    for &(ai, ei) in pairs {
                        let arr_arg = args.get(ai).copied();
                        let elem_arg = args.get(ei).copied();
                        // Pattern 1: a parameter value is stored into THIS array.
                        if arr_arg.is_some_and(|a| arr_ids.contains(&a))
                            && elem_arg.is_some_and(|e| param_ids.contains(&e))
                        {
                            return true;
                        }
                        // Pattern 2: an element read out of THIS array is stored into ANY OTHER
                        // array (a parameter array, or another local array via a wrapper such as
                        // fuzz.write_arr). That destination array now owns the shared element, so
                        // THIS array must be shallow-freed to avoid reclaiming it twice — unless a
                        // disown call already moved the slot's ownership at runtime. The arr_ids
                        // exclusion skips self-encapsulation (read out and written back).
                        if arr_arg.is_some_and(|a| !arr_ids.contains(&a))
                            && elem_arg.is_some_and(|e| {
                                read_out.contains(&e) && !disowned_elems.contains(&e)
                            })
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// True when an element read out of this (local) array is stored into a *destination* array that
    /// escapes the function — a parameter array or a returned array. The destination only borrows the
    /// element (read-out writes are marked borrowed), so this array still owns it; but the destination
    /// carries it beyond this scope, and the dynamic read index means this array cannot selectively
    /// free the rest. So the whole source array is left unfreed — it is encapsulated by an escaping
    /// array (invariant 1), and freeing it would leave the escaped destination with a dangling element.
    fn read_out_element_escapes_via_array(&self, array_alloc: &HeapAllocation) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == *array_alloc.function) else {
            return false;
        };
        let mut arr_ids: HashSet<ValueId> = HashSet::new();
        arr_ids.insert(array_alloc.alloc_ins.val);
        for (f, _, v) in &array_alloc.refs {
            if **f == *array_alloc.function {
                arr_ids.insert(*v);
            }
        }
        for (f, _, v) in &array_alloc.aliases {
            if *f == *array_alloc.function {
                arr_ids.insert(*v);
            }
        }
        // Arrays that leave this function: parameter arrays and (non-void) returned values.
        let mut escaping_dests: HashSet<ValueId> = func.params.iter().map(|p| p.val).collect();
        for b in &func.body {
            if let Some(TIR::Ret(_, ret_val)) = b.ins.last() {
                if ret_val.ty.is_some() {
                    escaping_dests.insert(ret_val.val);
                }
            }
        }
        // Reader callees (element read out of param k). Only the BORROWED direct writes matter
        // here: a borrowed store leaves ownership with this (source) array, so if its destination
        // escapes, this array must leak. An OWNED store (toy_write_to_arr / a write_arr wrapper)
        // transfers ownership to the destination, which then reclaims it — that is the shallow-free
        // path in `array_elements_escape`, not an escape of this array.
        let mut elem_read: HashMap<String, Vec<usize>> = HashMap::new();
        elem_read.insert("toy_read_from_arr".to_string(), vec![0]);
        let mut enc_pairs: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        enc_pairs.insert("toy_write_to_arr_borrowed".to_string(), vec![(0, 1)]);
        for cfg_f in &self.cfg_functions {
            if !cfg_f.parameter_encapsulates.is_empty() {
                elem_read.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.parameter_encapsulates.clone(),
                );
            }
        }
        for summaries in self.alias_detector.external_modules.values() {
            for s in summaries {
                if !s.encapsulated_parameters.is_empty() {
                    elem_read.insert(s.name.clone(), s.encapsulated_parameters.clone());
                }
            }
        }
        let call_args = |ins: &TIR| -> Option<(String, Vec<ValueId>)> {
            match ins {
                TIR::CallExternFunction(_, name, params, _, _, _)
                | TIR::CallLocalFunction(_, name, params, _, _) => {
                    Some(((**name).clone(), params.iter().map(|p| p.val).collect()))
                }
                _ => None,
            }
        };
        let mut read_out: HashSet<ValueId> = HashSet::new();
        for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
            if let Some((name, args)) = call_args(ins) {
                if let Some(ap) = elem_read.get(&name) {
                    if ap
                        .iter()
                        .any(|&k| args.get(k).is_some_and(|a| arr_ids.contains(a)))
                    {
                        read_out.insert(ins.get_id());
                    }
                }
            }
        }
        for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
            if let Some((name, args)) = call_args(ins) {
                if let Some(pairs) = enc_pairs.get(&name) {
                    for &(ai, ei) in pairs {
                        let arr_arg = args.get(ai).copied();
                        let elem_arg = args.get(ei).copied();
                        if arr_arg
                            .is_some_and(|a| escaping_dests.contains(&a) && !arr_ids.contains(&a))
                            && elem_arg.is_some_and(|e| read_out.contains(&e))
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// True when this allocation is stored into one of its own function's parameters (a side-effect
    /// escape, e.g. `arr[i] = x` where `arr` is a parameter). Such values are owned by the caller's
    /// array and must not be freed inside this function.
    fn allocation_encapsulated_by_param(&self, alloc: &HeapAllocation) -> bool {
        let func = {
            let builder = self.builder.borrow();
            match builder.funcs.iter().find(|f| *f.name == *alloc.function) {
                Some(f) => f.clone(),
                None => return false,
            }
        };

        // Build (callee_name -> [(arr_param_idx, elem_param_idx)]) for direct-write verification.
        // toy_write_to_arr is the primitive; wrapper functions (e.g. fuzz.write_arr) carry this
        // relationship in their param_encapsulates_pairs summary.
        let mut enc_pairs: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        enc_pairs.insert("toy_write_to_arr".to_string(), vec![(0, 1)]);
        enc_pairs.insert("toy_write_to_arr_borrowed".to_string(), vec![(0, 1)]);
        for cfg_f in &self.cfg_functions {
            if !cfg_f.param_encapsulates_pairs.is_empty() {
                enc_pairs.insert(
                    (*cfg_f.func.name).clone(),
                    cfg_f.param_encapsulates_pairs.clone(),
                );
            }
        }
        for summaries in self.alias_detector.external_modules.values() {
            for s in summaries {
                if !s.param_encapsulates_pairs.is_empty() {
                    enc_pairs.insert(s.name.clone(), s.param_encapsulates_pairs.clone());
                }
            }
        }

        alloc.encapsulators.iter().any(|(enc_func, _, enc_val)| {
            if enc_func.as_str() != func.name.as_ref() {
                return false;
            }
            if !func.params.iter().any(|p| p.val == *enc_val) {
                return false;
            }
            // Verify that alloc.alloc_ins.val or any intermediate encapsulator of alloc (other
            // than enc_val itself) is the element arg in some encapsulating call where enc_val is
            // the array arg. Including intermediate encapsulators handles the transitive case where
            // an alias of alloc is stored into the param (e.g. str_h → arr_h → %elem → p1).
            // Excluding enc_val itself avoids infinite recursion and spurious matches.
            let mut direct_write_seeds: HashSet<ValueId> = HashSet::from([alloc.alloc_ins.val]);
            let alias_ids: HashSet<ValueId> = alloc
                .aliases
                .iter()
                .filter(|(f, _, _)| f.as_str() == func.name.as_ref())
                .map(|(_, _, v)| *v)
                .collect();
            for (ef, _, ev) in &alloc.encapsulators {
                if ef.as_str() == func.name.as_ref()
                    && *ev != *enc_val
                    && *ev != alloc.alloc_ins.val
                    && !alias_ids.contains(ev)
                {
                    direct_write_seeds.insert(*ev);
                }
            }

            func.body.iter().any(|b| b.ins.iter().any(|ins| {
                let (callee_name, args): (&str, &Vec<SSAValue>) = match ins {
                    TIR::CallLocalFunction(_, name, args, _, _) => (name.as_ref(), args),
                    TIR::CallExternFunction(_, name, args, _, _, _) => (name.as_ref(), args),
                    TIR::WriteStructLiteral(_, struct_val, _, new_val) => {
                        if struct_val.val == *enc_val {
                            let mut visited = HashSet::new();
                            return self.value_may_match_seed_via_phi(
                                &func,
                                new_val.val,
                                &direct_write_seeds,
                                &mut visited,
                            );
                        }
                        return false;
                    }
                    _ => return false,
                };
                let Some(pairs) = enc_pairs.get(callee_name) else {
                    return false;
                };
                pairs.iter().any(|&(arr_idx, elem_idx)| {
                    args.get(arr_idx).is_some_and(|a| a.val == *enc_val)
                        && args.get(elem_idx).is_some_and(|e| {
                            let mut visited = HashSet::new();
                            if !self.value_may_match_seed_via_phi(
                                &func,
                                e.val,
                                &direct_write_seeds,
                                &mut visited,
                            ) {
                                return false;
                            }
                            // The element is param-encapsulated only if this write is certain to
                            // run. `mark_wrapper_writes_borrowed` never routes a PARAMETER
                            // destination to the borrowed variant, so a write that does happen
                            // always hands ownership to the caller's array -- suppressing the local
                            // free is then mandatory, or the caller's deep-free and the local free
                            // both reclaim it. Where the write is skippable (guarded, or inside an
                            // inner loop that may not run) the local keeps its free instead, since
                            // leaking is the lesser failure. Never predicts branch execution: only
                            // post-dominance counts, never the value of a guard.
                            self.write_definitely_runs_after_def(&func, e.val, b.id)
                        })
                })
            }))
        })
    }

    /// Determines if a given allocation escapes the function it was created in, escapes the program as a whole, or dies in the function
    fn allocation_escapes(&self, alloc: &HeapAllocation) -> EscapeType {
        let builder = self.builder.borrow();
        let func = builder
            .funcs
            .iter()
            .find(|f| *f.name == *alloc.function)
            .unwrap();
        let protected_ids = self.allocation_protected_values_in_function(alloc, func.name.as_ref());
        let is_param = func.params.iter().any(|p| p.val == alloc.alloc_ins.val);
        //params always freed by the caller
        if is_param {
            return EscapeType::EscapesFunction;
        }

        // A value stored into a parameter array (side-effect escape) is owned by the caller's
        // array, which escapes this function. By invariant 1 it must not be freed here; its
        // reclamation rides on the runtime's eviction free (on overwrite) or the array's
        // deep-free at its owner.
        if self.allocation_encapsulated_by_param(alloc) {
            return EscapeType::EscapesFunction;
        }

        // If the allocation was created by a call that returns an alias of one of its
        // arguments (and has no owned fields of its own), it is not a fresh allocation —
        // it points into existing memory and must not be freed separately.
        if self.allocation_is_returned_param_alias(alloc) {
            return EscapeType::EscapesProgram;
        }

        //alloc is returned
        for b in &func.body {
            if let Some(TIR::Ret(_, a)) = b.ins.last() {
                // Void returns use a sentinel SSAValue { val: 0, ty: None }; skip them to avoid
                // false positives when a param or other allocation happens to have val == 0.
                if a.ty.is_none() {
                    continue;
                }
                if a.val == alloc.alloc_ins.val {
                    return EscapeType::EscapesFunction;
                }
                if protected_ids.contains(&a.val) {
                    let ret_is_phi = func
                        .body
                        .iter()
                        .flat_map(|b| b.ins.iter())
                        .any(|ins| ins.get_id() == a.val && matches!(ins, TIR::Phi(_, _, _)));
                    if !ret_is_phi {
                        return EscapeType::EscapesFunction;
                    }
                }
                let mut visited = HashSet::new();
                if self.value_may_be_allocation_via_phi(&func, a.val, alloc, &mut visited) {
                    return EscapeType::EscapesFunction;
                }
            }
        }

        for b in &func.body {
            for i in &b.ins {
                match i {
                    TIR::CallExternFunction(_, callee_name, p, _, _, doesnt_take_ownership) => {
                        if Self::is_free_func_name(callee_name.as_ref()) {
                            continue;
                        }
                        for (idx, arg) in p.iter().enumerate() {
                            let is_alloc_ref = protected_ids.contains(&arg.val) || {
                                let mut visited = HashSet::new();
                                self.value_may_be_allocation_via_phi(
                                    &func,
                                    arg.val,
                                    alloc,
                                    &mut visited,
                                )
                            };

                            if is_alloc_ref {
                                if let Some(summary) = self
                                    .alias_detector
                                    .get_external_summary(callee_name.as_ref())
                                {
                                    if summary.escaped_parameters.contains(&idx) {
                                        return EscapeType::EscapesModule;
                                    }
                                } else if !doesnt_take_ownership.get(idx).copied().unwrap_or(false)
                                {
                                    return EscapeType::EscapesProgram;
                                }
                            }
                        }
                    }
                    _ => continue,
                };
            }
        }

        return EscapeType::DoesNotEscape;
    }

    /// determines if he block or any of its children reference the given allocation, has a cycle guard
    fn block_children_reference_allocation(
        &self,
        func: &CFGFunction,
        cfg_b: &CFGBlock,
        alloc: &HeapAllocation,
        tracked_blocks: &HashSet<BlockId>,
        visited: &mut HashSet<BlockId>,
        is_root: bool,
    ) -> bool {
        if visited.contains(&cfg_b.block) {
            return false;
        }
        visited.insert(cfg_b.block);

        // only check refs in non-root blocks (successors, not the candidate block itself)
        if !is_root {
            if tracked_blocks.contains(&cfg_b.block) {
                return true;
            }
        }

        if cfg_b.possible_output_blocks.is_empty() {
            return false;
        }

        for possible_output_block in &cfg_b.possible_output_blocks {
            let child = func
                .cfg_blocks
                .iter()
                .find(|b| b.block == *possible_output_block)
                .unwrap();
            if self.block_children_reference_allocation(
                func,
                child,
                alloc,
                tracked_blocks,
                visited,
                false,
            ) {
                return true;
            }
        }
        false
    }
    /// finds the function and the exact SSAValue where the allocation is initialized and must be freed
    fn find_owning_function(&self, alloc: &HeapAllocation) -> (String, SSAValue) {
        let mut current_func = alloc.function.clone();
        let mut current_val = alloc.alloc_ins.clone();
        let mut visited = HashSet::new();

        loop {
            if !visited.insert(current_func.to_string()) {
                return ((*current_func).clone(), current_val);
            }

            // find all callers that receive a value from current_func via CallLocalFunction
            // this is ludicrous and needs to be refactored into like 5 separate things.
            let callers: Vec<(Function, Block, SSAValue)> = {
                let builder = self.builder.borrow();
                //also I have seen egyptian hyreoglphyics that make more sense then 4 statements inside 8 lambdas and 2 flat maps.
                builder
                    .funcs
                    .iter()
                    .flat_map(|f| {
                        f.body.iter().flat_map(|b| {
                            b.ins.iter().filter_map(|i| {
                                if let TIR::CallLocalFunction(ret_id, name, _, _, ret_type) = i {
                                    if **name == *current_func {
                                        return Some((
                                            f.clone(),
                                            b.clone(),
                                            SSAValue {
                                                val: *ret_id,
                                                ty: Some(ret_type.clone()),
                                            },
                                        ));
                                    }
                                }
                                if let TIR::CallExternFunction(ret_id, name, _, _, ret_type, _) = i
                                {
                                    if **name == *current_func {
                                        return Some((
                                            f.clone(),
                                            b.clone(),
                                            SSAValue {
                                                val: *ret_id,
                                                ty: Some(ret_type.clone()),
                                            },
                                        ));
                                    }
                                }
                                None
                            })
                        })
                    })
                    .collect()
            };

            if callers.is_empty() {
                // nobody called us, we are the owner
                return ((*current_func).clone(), current_val);
            }

            let mut next_hop: Option<(Box<String>, SSAValue)> = None;
            for (caller_func, caller_block, new_val) in callers {
                // check if THIS function also escapes it
                let test_alloc = HeapAllocation {
                    function: caller_func.name.clone(),
                    alloc_ins: new_val.clone(),
                    block: caller_block.id,
                    refs: alloc
                        .refs
                        .iter()
                        .filter(|(f, _, _)| *f == caller_func.name)
                        .cloned()
                        .collect(),
                    allocation_id: alloc.allocation_id,
                    aliases: BTreeSet::new(),       //temp
                    encapsulators: BTreeSet::new(), //temp
                };
                if self.allocation_escapes(&test_alloc) == EscapeType::DoesNotEscape {
                    return ((*caller_func.name).clone(), new_val);
                }
                if next_hop.is_none() {
                    next_hop = Some((caller_func.name.clone(), new_val));
                }
            }

            if let Some((next_func, next_val)) = next_hop {
                current_func = next_func;
                current_val = next_val;
            } else {
                return ((*current_func).clone(), current_val);
            }
        }
    }
    ///takes an allocation and its owning function and marks the point where the free call should be inserted.
    fn process_non_escaping_allocation(
        &self,
        cfg_func: &CFGFunction,
        func: &Function,
        alloc: &HeapAllocation,
        insertion_points: &mut Vec<(String, BlockId, ValueId, SSAValue, String)>,
    ) {
        if !self.function_has_ssa(func, alloc.alloc_ins.val) {
            return;
        }
        let free_func = self.alloc_type_to_free_func(alloc);
        let origin_block_id = alloc.block;
        let Some(origin_cfg_block) = cfg_func
            .cfg_blocks
            .iter()
            .find(|b| b.block == origin_block_id)
        else {
            return;
        };

        let mut visited: HashSet<BlockId> = HashSet::new();
        let mut tracked_blocks =
            self.allocation_tracked_blocks_in_function(alloc, func.name.as_ref());
        if std::env::var("TOY_DEBUG_CTLA").is_ok() {
            eprintln!("[CTLA_DEBUG] alloc val={} func={} block={} refs={:?} tracked={:?}", alloc.alloc_ins.val, func.name, origin_block_id, alloc.refs, tracked_blocks);
        }

        // Also track blocks where encapsulator values are used — if an encapsulator
        // (e.g. an outer array holding this allocation) is still live in a child block,
        // this allocation must not be freed until the encapsulator is.
        for (enc_func, _, enc_vid) in &alloc.encapsulators {
            if enc_func.as_str() == func.name.as_ref() {
                let enc_set = HashSet::from([*enc_vid]);
                for block in &func.body {
                    if block
                        .ins
                        .iter()
                        .any(|ins| self.instruction_uses_any_value(ins, &enc_set))
                    {
                        tracked_blocks.insert(block.id);
                    }
                }
            }
        }

        let has_child_refs = self.block_children_reference_allocation(
            cfg_func,
            origin_cfg_block,
            alloc,
            &tracked_blocks,
            &mut visited,
            true,
        );

        if !has_child_refs {
            if self.block_returns_allocation_or_alias(func, origin_block_id, alloc) {
                return;
            }
            let insertion_idx = if free_func == "toy_free_arr"
                || free_func == "toy_deep_free_arr"
            {
                func.body
                    .iter()
                    .find(|b| b.id == origin_block_id)
                    .map(|b| b.ins.len().saturating_sub(1))
                    .unwrap()
            } else {
                self.free_insertion_index_for_block(func, origin_block_id, alloc)
            };
            insertion_points.push((
                *func.name.clone(),
                origin_block_id,
                insertion_idx,
                alloc.alloc_ins.clone(),
                free_func,
            ));
            return;
        }

        // Compute blocks dominated by origin to find exit points for the allocation's scope.
        let dominated = self.blocks_dominated_by(cfg_func, origin_block_id);

        for cfg_block in &cfg_func.cfg_blocks {
            if !dominated.contains(&cfg_block.block) {
                continue;
            }
            let is_exit = cfg_block.possible_output_blocks.is_empty()
                || cfg_block
                    .possible_output_blocks
                    .iter()
                    .all(|s| !dominated.contains(s));
            if !is_exit {
                continue;
            }

            let Some(block) = func.body.iter().find(|b| b.id == cfg_block.block) else {
                continue;
            };

            // Blocks with no successors that aren't Ret (e.g. panic) — skip
            if cfg_block.possible_output_blocks.is_empty()
                && !matches!(block.ins.last(), Some(TIR::Ret(_, _)))
            {
                continue;
            }

            if self.block_returns_allocation_or_alias(func, cfg_block.block, alloc) {
                continue;
            }

            let insertion_idx =
                if free_func == "toy_free_arr"
                    || free_func == "toy_deep_free_arr"
                {
                    block.ins.len().saturating_sub(1)
                } else {
                    self.free_insertion_index_for_block(func, cfg_block.block, alloc)
                };

            insertion_points.push((
                *func.name.clone(),
                cfg_block.block,
                insertion_idx,
                alloc.alloc_ins.clone(),
                free_func.clone(),
            ));
        }
    }
    /// Blocks that lie on a cycle (loop body): a block B is in a loop iff B is reachable from one of
    /// its own successors. An instruction in such a block may execute many times.
    fn blocks_in_any_loop(&self, cfg_func: &CFGFunction) -> HashSet<BlockId> {
        let mut in_loop: HashSet<BlockId> = HashSet::new();
        for cb in &cfg_func.cfg_blocks {
            let start = cb.block;
            let mut visited: HashSet<BlockId> = HashSet::new();
            let mut queue: VecDeque<BlockId> =
                cb.possible_output_blocks.iter().cloned().collect();
            while let Some(b) = queue.pop_front() {
                if b == start {
                    in_loop.insert(start);
                    break;
                }
                if !visited.insert(b) {
                    continue;
                }
                if let Some(nb) = cfg_func.cfg_blocks.iter().find(|c| c.block == b) {
                    queue.extend(nb.possible_output_blocks.iter().cloned());
                }
            }
        }
        in_loop
    }

    /// Returns the set of blocks dominated by `origin` in the given CFG function.
    /// A block B is dominated by `origin` if every path from the entry block to B
    /// passes through `origin`.
    fn blocks_dominated_by(
        &self,
        cfg_func: &CFGFunction,
        origin: BlockId,
    ) -> HashSet<BlockId> {
        let entry = cfg_func.cfg_blocks[0].block;
        let mut reachable: HashSet<BlockId> = HashSet::new();
        let mut queue: VecDeque<BlockId> = VecDeque::new();
        if entry != origin {
            reachable.insert(entry);
            queue.push_back(entry);
        }
        while let Some(b) = queue.pop_front() {
            if let Some(cfg_b) = cfg_func.cfg_blocks.iter().find(|cb| cb.block == b) {
                for &succ in &cfg_b.possible_output_blocks {
                    if succ != origin && !reachable.contains(&succ) {
                        reachable.insert(succ);
                        queue.push_back(succ);
                    }
                }
            }
        }
        let all_blocks: HashSet<BlockId> =
            cfg_func.cfg_blocks.iter().map(|b| b.block).collect();
        let mut dominated: HashSet<BlockId> =
            all_blocks.difference(&reachable).cloned().collect();
        dominated.insert(origin);
        dominated
    }

    /// determines if a given ssa value is in the given function body or parameters
    fn function_has_ssa(&self, func: &Function, value_id: ValueId) -> bool {
        if func.params.iter().any(|p| p.val == value_id) {
            return true;
        }
        func.body
            .iter()
            .any(|b| b.ins.iter().any(|ins| ins.get_id() == value_id))
    }

    /// Returns the instruction at the given function, block, and value, note the inputs are id's NOT indexes
    /// Resolves the constant value of an `IConst` SSA value within a function (used to decode the
    /// element-type code carried by a `toy_write_to_arr` call).
    fn resolve_iconst(&self, function_name: &str, value_id: ValueId) -> Option<i64> {
        self.builder
            .borrow()
            .funcs
            .iter()
            .find(|f| *f.name == function_name)
            .and_then(|f| {
                f.body.iter().flat_map(|b| b.ins.iter()).find_map(|ins| {
                    if let TIR::IConst(id, v, _) = ins {
                        (*id == value_id).then_some(*v)
                    } else {
                        None
                    }
                })
            })
    }

    fn get_alloc_ins(
        &self,
        function_name: &str,
        block_id: BlockId,
        value_id: ValueId,
    ) -> Option<TIR> {
        self.builder
            .borrow()
            .funcs
            .iter()
            .find(|f| *f.name == function_name)
            .and_then(|f| f.body.iter().find(|b| b.id == block_id))
            .and_then(|b| b.ins.iter().find(|ins| ins.get_id() == value_id))
            .cloned()
    }
    /// crude doubleplusungood function that tests if a given function name matches 3 known to return arrays
    fn is_array_allocation_call_name(&self, name: &str) -> bool {
        return name == "toy_malloc_arr" || name == "std::sys::argv" || name == "toy_sys_get_argv";
    }
    /// tries to determine if a function returns an array by name, this is bad however and should in future just ask the TIRBuilder
    fn function_returns_array_allocation(&self, function_name: &str) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == function_name) else {
            return false;
        };

        for block in &func.body {
            if let Some(TIR::Ret(_, ret_ssa)) = block.ins.last() {
                if let Some(ins) = block.ins.iter().find(|i| i.get_id() == ret_ssa.val) {
                    if let TIR::CallExternFunction(_, f_box, _, _, _, _) = ins {
                        if self.is_array_allocation_call_name(f_box) {
                            return true;
                        }
                    }
                }
            }
        }
        return false;
    }
    fn function_returns_struct_allocation(&self, function_name: &str) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == function_name) else {
            return false;
        };

        for block in &func.body {
            if let Some(TIR::Ret(_, ret_ssa)) = block.ins.last() {
                if let Some(ins) = block.ins.iter().find(|i| i.get_id() == ret_ssa.val) {
                    if let TIR::CallExternFunction(_, f_box, _, _, _, _) = ins {
                        if f_box.as_ref() == "toy_malloc_struct" {
                            return true;
                        }
                    }
                }
            }
        }
        return false;
    }
    /// matches the allocation type to the type of free needed (regular or array), returns that function name
    /// For a LOCAL struct allocation (`toy_malloc_struct`, instrumented by
    /// `instrument_struct_ownership`), returns every `str`/array (`Ptr`) heap field with its
    /// array-ness — the set to reclaim (ownership-gated) at struct death. Returns `None` when
    /// `alloc_val` is not a local `toy_malloc_struct` (e.g. a struct returned from a call), which
    /// stays on the static free path.
    fn instrumented_struct_heap_fields(
        &self,
        func_name: &str,
        alloc_val: ValueId,
    ) -> Option<Vec<OwnedField>> {
        let builder = self.builder.borrow();
        let func = builder.funcs.iter().find(|f| *f.name == func_name)?;
        let (struct_lit, _) = func.body.iter().flat_map(|b| b.ins.iter()).find_map(|ins| {
            match ins {
                TIR::CallExternFunction(id, name, args, _, _, _)
                    if *id == alloc_val && name.as_ref() == "toy_malloc_struct" =>
                {
                    args.get(1).map(|a| (a.val, ()))
                }
                _ => None,
            }
        })?;
        let Some(TIR::CreateStructLiteral(_, TirType::StructInterface(types), _)) = func
            .body
            .iter()
            .flat_map(|b| b.ins.iter())
            .find(|i| i.get_id() == struct_lit)
        else {
            return Some(vec![]);
        };
        let mut fields = vec![];
        for (i, t) in types.iter().enumerate() {
            if matches!(t, TirType::Ptr) {
                let is_array = self.struct_field_holds_array(func_name, alloc_val, i);
                fields.push(OwnedField { index: i, is_array });
            }
        }
        Some(fields)
    }

    /// Emits per-field ownership bookkeeping so a struct's `str`/array fields are freed exactly once
    /// even across field overwrites. Mirrors the array `owned[]` model:
    ///  - after `toy_malloc_struct`, register the initial per-field ownership bitmap;
    ///  - after each field overwrite (`s.f = x`), free the evicted old value ONLY if the struct owned
    ///    it, then record whether it now owns the newly written value.
    /// The evicted `ReadStructLiteral` value is thereafter reclaimed here, so `process_allocation`
    /// suppresses its normal free; the surviving field is reclaimed (ownership-gated) at struct death.
    /// Only `str`/array (`Ptr`) fields are instrumented — nested-struct fields keep their existing
    /// handling (bug_29), scalars are never heap.
    fn instrument_struct_ownership(&mut self) {
        // (func, malloc_result_id, initial_bitmap, packed_field_type_codes)
        let mut inits: Vec<(String, ValueId, i64, i64)> = vec![];
        // (func, write_id, struct_val, field_idx, displaced_old, ty_code, new_owned)
        let mut writes: Vec<(String, ValueId, SSAValue, u64, Option<SSAValue>, i64, bool)> = vec![];
        {
            let builder = self.builder.borrow();
            for func in &builder.funcs {
                for block in &func.body {
                    for (ii, ins) in block.ins.iter().enumerate() {
                        match ins {
                            TIR::CallExternFunction(id, name, args, _, _, _)
                                if name.as_ref() == "toy_malloc_struct" =>
                            {
                                let Some(lit) = args.get(1) else { continue };
                                let bitmap = self.struct_init_ownership_bitmap(func, lit.val);
                                let packed = self.struct_field_type_packed(func, lit.val, *id);
                                inits.push(((*func.name).clone(), *id, bitmap, packed));
                            }
                            TIR::WriteStructLiteral(wid, struct_val, field_idx, new_val) => {
                                let Some(TirType::StructInterface(types)) = &struct_val.ty else {
                                    continue;
                                };
                                let Some(fty) = types.get(*field_idx as usize) else { continue };
                                // Instrument only str/array (Ptr) fields.
                                let ty_code = match fty {
                                    TirType::Ptr => {
                                        if self.struct_field_holds_array(
                                            &func.name,
                                            struct_val.val,
                                            *field_idx as usize,
                                        ) {
                                            1
                                        } else {
                                            0
                                        }
                                    }
                                    _ => continue,
                                };
                                let displaced =
                                    block.ins[..ii].iter().rev().find_map(|i| match i {
                                        TIR::ReadStructLiteral(rid, sv, fi)
                                            if sv.val == struct_val.val && *fi == *field_idx =>
                                        {
                                            Some(SSAValue { val: *rid, ty: Some(TirType::Ptr) })
                                        }
                                        _ => None,
                                    });
                                let new_owned = self.write_value_owned_by_struct(
                                    func,
                                    block.id,
                                    struct_val.val,
                                    new_val.val,
                                );
                                writes.push((
                                    (*func.name).clone(),
                                    *wid,
                                    struct_val.clone(),
                                    *field_idx,
                                    displaced,
                                    ty_code,
                                    new_owned,
                                ));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if inits.is_empty() && writes.is_empty() {
            return;
        }
        let mut builder = self.builder.borrow_mut();
        for (fname, body_id, bitmap, packed) in inits {
            builder.splice_owned_call_after(
                &fname,
                body_id,
                "toy_struct_init_owned",
                vec![
                    OwnedCallArg::Val(SSAValue { val: body_id, ty: Some(TirType::Ptr) }),
                    OwnedCallArg::Const(bitmap),
                ],
            );
            builder.splice_owned_call_after(
                &fname,
                body_id,
                "toy_struct_init_types",
                vec![
                    OwnedCallArg::Val(SSAValue { val: body_id, ty: Some(TirType::Ptr) }),
                    OwnedCallArg::Const(packed),
                ],
            );
        }
        for (fname, write_id, struct_val, field_idx, displaced, ty_code, new_owned) in writes {
            // Insert set_owned first, then free-if-owned, so after both inserts the runtime order is
            // [free-if-owned, set_owned]: free the evicted value against the OLD bit, then record the
            // new value's ownership.
            builder.splice_owned_call_after(
                &fname,
                write_id,
                "toy_struct_set_owned",
                vec![
                    OwnedCallArg::Val(struct_val.clone()),
                    OwnedCallArg::Const(field_idx as i64),
                    OwnedCallArg::Const(if new_owned { 1 } else { 0 }),
                ],
            );
            if let Some(old) = displaced {
                builder.splice_owned_call_after(
                    &fname,
                    write_id,
                    "toy_struct_free_field_if_owned",
                    vec![
                        OwnedCallArg::Val(struct_val.clone()),
                        OwnedCallArg::Const(field_idx as i64),
                        OwnedCallArg::Val(old),
                        OwnedCallArg::Const(ty_code),
                    ],
                );
            }
        }
    }

    /// Initial ownership bitmap for a struct literal: bit `i` set iff field `i` is an owned heap
    /// `str`/array field (a `Ptr` field the struct owns, i.e. not borrowed per
    /// `borrowed_struct_literal_fields`). Scalar and nested-struct fields leave their bit clear.
    fn struct_init_ownership_bitmap(&self, func: &Function, struct_lit_val: ValueId) -> i64 {
        let Some(TIR::CreateStructLiteral(_, TirType::StructInterface(types), _)) = func
            .body
            .iter()
            .flat_map(|b| b.ins.iter())
            .find(|i| i.get_id() == struct_lit_val)
        else {
            return 0;
        };
        let borrowed = self.borrowed_struct_literal_fields(func, struct_lit_val);
        let mut bitmap: u64 = 0;
        for (i, t) in types.iter().enumerate() {
            if matches!(t, TirType::Ptr) && !borrowed.contains(&i) {
                bitmap |= 1u64 << i;
            }
        }
        bitmap as i64
    }

    /// Packed per-field type codes for `toy_struct_init_types` (2 bits per field, first 32 fields):
    /// 0 = scalar (never freed by the runtime walk), 1 = str, 2 = array, 3 = nested struct. Gives
    /// `toy_free_struct` enough layout to free still-owned fields at a RUNTIME death site (an
    /// element of a deep-freed returned array), where no compile-time splice can inject the ty_code.
    fn struct_field_type_packed(
        &self,
        func: &Function,
        struct_lit_val: ValueId,
        struct_body_val: ValueId,
    ) -> i64 {
        let Some(TIR::CreateStructLiteral(_, TirType::StructInterface(types), _)) = func
            .body
            .iter()
            .flat_map(|b| b.ins.iter())
            .find(|i| i.get_id() == struct_lit_val)
        else {
            return 0;
        };
        let mut packed: u64 = 0;
        for (i, t) in types.iter().enumerate().take(32) {
            let code: u64 = match t {
                TirType::Ptr => {
                    if self.struct_field_holds_array(&func.name, struct_body_val, i) {
                        2
                    } else {
                        1
                    }
                }
                TirType::StructInterface(_) => 3,
                _ => 0,
            };
            packed |= code << (2 * i);
        }
        packed as i64
    }

    /// True when a value written into a struct field (`s.f = value`) is owned by the struct (it must
    /// free it) rather than borrowed. Borrowed = a parameter (caller-owned) or an array-element read
    /// (owned by its source array). Any other written value is owned by the struct — this matches
    /// `allocation_written_into_struct_field`, which suppresses such a value's own free on the basis
    /// that the struct reclaims it. (Values kept alive independently are the borrowed-literal case,
    /// handled at struct-creation time by `borrowed_struct_literal_fields`, not here.)
    fn write_value_owned_by_struct(
        &self,
        func: &Function,
        write_block: BlockId,
        struct_val: ValueId,
        new_val: ValueId,
    ) -> bool {
        if func.params.iter().any(|p| p.val == new_val) {
            return false;
        }
        if self.value_is_array_element_read(func, new_val) {
            return false;
        }
        // A value defined in a block that strictly dominates this write outlives the struct's
        // construction — it has its own binding and its own free. The struct only borrows it, so a
        // conditional/skipped write can't strand it and the struct's death can't double-free it —
        // provided the struct itself is local (an escaping struct must keep the field alive).
        if self.value_defined_in_dominating_block(func, new_val, write_block)
            && !self.value_escapes_function(func, struct_val, &mut HashSet::new())
        {
            return false;
        }
        true
    }

    /// True when `val`'s defining block strictly dominates `site_block` — i.e. `val` is defined in
    /// an outer block that every path to `site_block` passes through. Such a value has its own
    /// binding and outlives anything constructed at `site_block`, so a container built there only
    /// borrows it. Never predicts branch execution: pure dominance.
    /// True when the write at `site_block` is guaranteed to run once `val` exists: `val`'s def block
    /// is the write site itself, or every path from that def block to a function exit passes through
    /// it.
    ///
    /// Dominance answers the opposite question. That the def block dominates the write says the
    /// write is REACHED FROM the def, not that it HAPPENS -- a write parked inside an `if` or an
    /// inner loop is dominated by the def and still skippable. Ownership transfer needs the latter,
    /// so it needs post-dominance.
    fn write_definitely_runs_after_def(
        &self,
        func: &Function,
        val: ValueId,
        site_block: BlockId,
    ) -> bool {
        let Some(cfg_func) = self.cfg_functions.iter().find(|f| *f.func.name == *func.name) else {
            return false;
        };
        let Some(def_block) = func
            .body
            .iter()
            .find(|b| b.ins.iter().any(|i| i.get_id() == val))
            .map(|b| b.id)
        else {
            return false;
        };
        if def_block == site_block {
            return true;
        }
        // Walk forward from the def without ever entering the write block. Reaching a block with no
        // successors means there is a path to a return that skips the write.
        let mut visited: HashSet<BlockId> = HashSet::new();
        let mut stack: Vec<BlockId> = vec![def_block];
        while let Some(b) = stack.pop() {
            if b == site_block || !visited.insert(b) {
                continue;
            }
            let Some(cfg_b) = cfg_func.cfg_blocks.iter().find(|cb| cb.block == b) else {
                continue;
            };
            if cfg_b.possible_output_blocks.is_empty() {
                return false;
            }
            stack.extend(cfg_b.possible_output_blocks.iter().copied());
        }
        true
    }

    fn value_defined_in_dominating_block(
        &self,
        func: &Function,
        val: ValueId,
        site_block: BlockId,
    ) -> bool {
        let Some(cfg_func) = self.cfg_functions.iter().find(|f| *f.func.name == *func.name)
        else {
            return false;
        };
        let Some(def_block) = func
            .body
            .iter()
            .find(|b| b.ins.iter().any(|i| i.get_id() == val))
            .map(|b| b.id)
        else {
            return false;
        };
        def_block != site_block
            && self.blocks_dominated_by(cfg_func, def_block).contains(&site_block)
    }

    /// True when struct field `field_idx` of the struct value `struct_val` holds a heap array
    /// (not a plain str/scalar). `TirType` cannot tell str from array (both `Ptr`), so array-ness is
    /// recovered from the values that populate the slot: the struct literal's initial field value
    /// and any `s.f = x` write. If any is a `toy_malloc_arr` (or a call returning an array), the
    /// field is an array and its evicted value must be deep-freed.
    fn struct_field_holds_array(
        &self,
        func_name: &str,
        struct_val: ValueId,
        field_idx: usize,
    ) -> bool {
        let builder = self.builder.borrow();
        let Some(func) = builder.funcs.iter().find(|f| *f.name == func_name) else {
            return false;
        };
        let find_ins = |vid: ValueId| {
            func.body.iter().flat_map(|b| b.ins.iter()).find(|i| i.get_id() == vid)
        };
        let mut candidate_vals: Vec<ValueId> = vec![];
        // The struct literal behind struct_val: toy_malloc_struct(size, struct_literal).
        if let Some(TIR::CallExternFunction(_, name, args, _, _, _)) = find_ins(struct_val) {
            if name.as_ref() == "toy_malloc_struct" {
                if let Some(lit_ssa) = args.get(1) {
                    if let Some(TIR::CreateStructLiteral(_, _, fields)) = find_ins(lit_ssa.val) {
                        if let Some(fv) = fields.get(field_idx) {
                            candidate_vals.push(fv.val);
                        }
                    }
                }
            }
        }
        // Any `s.f = x` write to this slot.
        for ins in func.body.iter().flat_map(|b| b.ins.iter()) {
            if let TIR::WriteStructLiteral(_, sv, idx, new_val) = ins {
                if sv.val == struct_val && *idx as usize == field_idx {
                    candidate_vals.push(new_val.val);
                }
            }
        }
        candidate_vals.iter().any(|v| match find_ins(*v) {
            Some(TIR::CallExternFunction(_, n, _, _, _, _)) => {
                self.is_array_allocation_call_name(n.as_ref())
            }
            Some(TIR::CallLocalFunction(_, n, _, _, _)) => {
                self.function_returns_array_allocation(n.as_ref())
            }
            _ => false,
        })
    }

    fn alloc_type_to_free_func(&self, alloc: &HeapAllocation) -> String {
        let alloc_ins = self.get_alloc_ins(&alloc.function, alloc.block, alloc.alloc_ins.val);

        let Some(alloc_ins) = alloc_ins else {
            return "toy_free".to_string();
        };

        match alloc_ins {
            TIR::CallExternFunction(_, f_box, params, _, ret_type, _) => {
                //that argv thing is hacky but I dont know how to say under the hood it calls toy_malloc_arr
                if self.is_array_allocation_call_name(f_box.as_ref()) {
                    // The array owns its elements: deep-free reclaims any still-live slot contents
                    // (survivors) when the element type is heap-owned. toy_malloc_arr encodes the
                    // element-type code as its 2nd arg (str=0, struct=8, nested-array=4..7).
                    let elem_code = if f_box.as_ref() == "toy_malloc_arr" {
                        params
                            .get(1)
                            .and_then(|p| self.resolve_iconst(&alloc.function, p.val))
                    } else {
                        None
                    };
                    let heap_elem = matches!(
                        elem_code,
                        Some(0) | Some(4) | Some(5) | Some(6) | Some(7) | Some(8)
                    );
                    // Deep-free reclaims survivors for heap-element arrays — but only when the array
                    // uniquely owns its elements. If an element escapes to a parameter (shared with
                    // the caller), shallow-free; the caller reclaims the shared element.
                    return if heap_elem && !self.array_elements_escape(alloc) {
                        "toy_deep_free_arr".to_string()
                    } else {
                        "toy_free_arr".to_string()
                    };
                } else if f_box.as_ref() == "toy_malloc_struct" {
                    return "toy_free_struct".to_string();
                }
                // Non-allocator extern funcs: check return type to pick the right free
                if matches!(ret_type, TirType::StructInterface(_)) {
                    return "toy_free_struct".to_string();
                }
                return "toy_free".to_string();
            }
            // For local function calls that return heap-allocated values (strings),
            TIR::CallLocalFunction(_, callee_name, _, _, _) => {
                if self.function_returns_array_allocation(callee_name.as_ref()) {
                    return "toy_deep_free_arr".to_string();
                } else if self.function_returns_struct_allocation(callee_name.as_ref()) {
                    return "toy_free_struct".to_string();
                }
                return "toy_free".to_string();
            }
            TIR::CallFuncPtr(_, _, _, _, _) => {
                // Pointer calls do not encode array-vs-scalar ownership metadata here.
                // Default to scalar free to avoid dropping heap strings from lambdas.
                //this will cause errors
                return "toy_free".to_string();
            }
            // A struct-field value surfaced by an overwrite (eviction). A struct-typed field needs
            // the struct free (8-byte size prefix); an array field must be deep-freed so its own
            // heap elements are reclaimed and its ToyArr box is dropped correctly; a plain str field
            // frees as a scalar pointer. TirType collapses str and array both to Ptr, so array-ness
            // is recovered from how the field slot is populated (see `struct_field_holds_array`).
            TIR::ReadStructLiteral(_, struct_val, field_idx) => {
                if matches!(alloc.alloc_ins.ty, Some(TirType::StructInterface(_))) {
                    return "toy_free_struct".to_string();
                }
                if self.struct_field_holds_array(
                    &alloc.function,
                    struct_val.val,
                    field_idx as usize,
                ) {
                    return "toy_deep_free_arr".to_string();
                }
                return "toy_free".to_string();
            }
            _ => return "toy_free".to_string(),
        };
    }

    /// Look up return_owned_fields for a struct allocation by finding its allocating call
    /// and checking the external summary for that function.
    fn get_return_owned_fields_for_alloc(&self, func_name: &str, alloc_val: ValueId) -> Vec<OwnedField> {
        let builder = self.builder.borrow();
        let func = builder.funcs.iter().find(|f| *f.name == func_name);
        let Some(func) = func else { return vec![] };
        let alloc_ins = func
            .body
            .iter()
            .flat_map(|b| b.ins.iter())
            .find(|ins| ins.get_id() == alloc_val);
        match alloc_ins {
            // A local struct (`P{..}`) lowers to `toy_malloc_struct(size, struct_literal)`. Its owned
            // heap fields come straight from the struct literal, so it gets the same field deep-free
            // treatment as a struct returned from a function.
            Some(TIR::CallExternFunction(_, callee_name, args, _, _, _))
                if callee_name.as_ref() == "toy_malloc_struct" =>
            {
                let Some(struct_lit) = args.get(1) else {
                    return vec![];
                };
                let mut fields = self.alias_detector.owned_fields_of_struct_value(
                    func,
                    struct_lit.val,
                    &self.cfg_functions,
                );
                // Struct-typed fields (nested structs) need a recursive struct free that isn't
                // implemented yet; freeing them as plain pointers would crash/leak. Drop them so
                // only str / array fields are deep-freed (the rest stay on the normal pipeline).
                if let Some(TIR::CreateStructLiteral(_, TirType::StructInterface(types), _)) = func
                    .body
                    .iter()
                    .flat_map(|b| b.ins.iter())
                    .find(|ins| ins.get_id() == struct_lit.val)
                {
                    fields.retain(|f| {
                        !matches!(types.get(f.index), Some(TirType::StructInterface(_)))
                    });
                }
                // Borrowed fields (outer-block values that outlive the struct) are freed by
                // their own pipeline; deep-freeing them here would free too early.
                let borrowed = self.borrowed_struct_literal_fields(func, struct_lit.val);
                fields.retain(|f| !borrowed.contains(&f.index));
                fields
            }
            Some(TIR::CallLocalFunction(_, callee_name, _, _, _))
            | Some(TIR::CallExternFunction(_, callee_name, _, _, _, _)) => {
                // Check local cfg_functions first
                if let Some(cfg_f) = self.cfg_functions.iter().find(|f| *f.func.name == **callee_name) {
                    if !cfg_f.return_owned_fields.is_empty() {
                        return cfg_f.return_owned_fields.clone();
                    }
                }
                // Check external summaries
                if let Some(summary) = self.alias_detector.get_external_summary(callee_name.as_ref()) {
                    return summary.return_owned_fields.clone();
                }
                vec![]
            }
            _ => vec![],
        }
    }

    /// runs the full pipeline to mark (or intentionally leak) a given allocation
    fn process_allocation(
        &mut self,
        alloc: &mut HeapAllocation,
        insertion_points: &mut Vec<(String, BlockId, ValueId, SSAValue, String)>,
    ) {
        let func = {
            let builder = self.builder.borrow();
            builder
                .funcs
                .iter()
                .find(|f| *f.name == *alloc.function)
                .cloned()
                .unwrap()
        };
        self.alias_detector
            .find_aliases_and_encapsulators(alloc, &mut self.cfg_functions);
        let is_param = func.params.iter().any(|p| p.val == alloc.alloc_ins.val);
        if is_param {
            return;
        }
        // Overwriting a struct field (`s.f = x`) surfaces the evicted old value as a
        // ReadStructLiteral. That eviction is now reclaimed elsewhere, so never free it on the normal
        // pipeline (doing so double-frees): str/array field evictions are freed (ownership-gated) by
        // `instrument_struct_ownership`, and a nested-struct field's evicted value is reclaimed by its
        // own malloc allocation (bug_29).
        if func.body.iter().flat_map(|b| b.ins.iter()).any(|ins| {
            ins.get_id() == alloc.alloc_ins.val && matches!(ins, TIR::ReadStructLiteral(_, _, _))
        }) {
            return;
        }
        let cfg_func = self
            .cfg_functions
            .iter()
            .find(|f| f.func.name == func.name)
            .unwrap();
        // A value stored into a parameter array is owned by the caller's array (invariant 1);
        // do not free it here. The runtime's eviction free carries reclamation instead.
        if self.allocation_encapsulated_by_param(&alloc) {
            return;
        }
        // A value read out of an array is owned by that array (encapsulated by it); it is
        // reclaimed by the array's deep-free and must never be freed here, even when it is also
        // used elsewhere (e.g. fed to toy_concat) — that use is a borrow, not ownership.
        if self.allocation_is_array_element_read(&alloc) {
            return;
        }
        // An array whose read-out element is carried off by an escaping destination array (a param
        // or returned array borrows it) is itself encapsulated by that escaping array: it must be
        // left unfreed, else the escaped destination would hold a dangling element (invariant 1).
        if self.read_out_element_escapes_via_array(&alloc) {
            return;
        }
        // A value stored into a local array is owned by that array: it is reclaimed by the array's
        // deep-free (if it survives) or by the runtime's eviction free (if overwritten), never by a
        // per-element free — which would double-free. Exceptions where the array only borrows it
        // (mark its writes borrowed, free it via its own site): the value also has an independent
        // use (it outlives the array slot, e.g. a named local read after the write), or every
        // destination array shallow-frees (elements escape) and so can never reclaim it.
        if self.allocation_written_into_array(&alloc) {
            if self.allocation_used_outside_array(&alloc)
                || self.written_only_into_shallow_freed_arrays(&alloc)
                || self.array_write_dominated_by_def(&alloc)
                || self.allocation_read_out_and_used_later(&alloc)
            {
                self.mark_array_writes_borrowed(&alloc);
            } else {
                return;
            }
        }
        // A value owned by a struct field is reclaimed via the struct's eviction + owned-field
        // deep-free, never by a per-value free here.
        if self.allocation_written_into_struct_field(&alloc) {
            return;
        }
        let escape_type = self.allocation_escapes(&alloc);
        if escape_type == EscapeType::EscapesProgram || escape_type == EscapeType::EscapesModule {
            //at this pont let it leak, it it escapes the program
            return;
        } else if escape_type == EscapeType::DoesNotEscape {
            //if in this branch, the allocation dies in ths function
            self.process_non_escaping_allocation(cfg_func, &func, &alloc, insertion_points);
        } else {
            let (owning_func_name, owning_val) = self.find_owning_function(&alloc);

            let owning_func = {
                let builder = self.builder.borrow();
                builder
                    .funcs
                    .iter()
                    .find(|f| *f.name == owning_func_name)
                    .cloned()
                    .unwrap()
            };

            // find the block containing the call site (where owning_val was defined)
            let owning_block_id = owning_func
                .body
                .iter()
                .find(|b| b.ins.iter().any(|i| i.get_id() == owning_val.val))
                .unwrap()
                .id;

            let owned_alloc = HeapAllocation {
                block: owning_block_id,
                function: Box::new(owning_func_name.clone()),
                alloc_ins: owning_val,
                allocation_id: alloc.allocation_id,
                refs: alloc
                    .refs
                    .iter()
                    .filter(|(f, _, _)| **f == owning_func_name)
                    .cloned()
                    .collect(),
                aliases: alloc
                    .aliases
                    .iter()
                    .filter(|(f, _, _)| *f == owning_func_name)
                    .cloned()
                    .collect(),
                encapsulators: alloc
                    .encapsulators
                    .iter()
                    .filter(|(f, _, _)| *f == owning_func_name)
                    .cloned()
                    .collect(),
            };

            // Re-run the encapsulation checks rooted at the owning function: a call-returned
            // value (e.g. an array literal element that is a function call) has its array write
            // in the owner, not in the function that ran toy_malloc, so the checks above missed it.
            if self.allocation_encapsulated_by_param(&owned_alloc) {
                return;
            }
            if self.allocation_written_into_array(&owned_alloc) {
                if self.allocation_used_outside_array(&owned_alloc)
                    || self.written_only_into_shallow_freed_arrays(&owned_alloc)
                    || self.array_write_dominated_by_def(&owned_alloc)
                    || self.allocation_read_out_and_used_later(&owned_alloc)
                {
                    self.mark_array_writes_borrowed(&owned_alloc);
                } else {
                    return;
                }
            }
            if self.allocation_written_into_struct_field(&owned_alloc) {
                return;
            }

            let owning_cfg_func = self
                .cfg_functions
                .iter()
                .find(|f| *f.func.name == owning_func_name)
                .unwrap();

            self.process_non_escaping_allocation(
                owning_cfg_func,
                &owning_func,
                &owned_alloc,
                insertion_points,
            );
        }
    }
    /// For each local function, finds pairs (arr_param_idx, elem_param_idx) where the function
    /// directly calls toy_write_to_arr(param[arr], param[elem], ...).
    fn populate_param_encapsulates_pairs(funcs: &mut Vec<CFGFunction>) {
        for cfg_f in funcs.iter_mut() {
            let mut pairs: Vec<(usize, usize)> = vec![];
            for block in &cfg_f.func.body {
                for ins in &block.ins {
                    if let TIR::CallExternFunction(_, name, wp, _, _, _) = ins {
                        if matches!(
                            name.as_str(),
                            "toy_write_to_arr"
                                | "toy_write_to_arr_borrowed"
                        ) && wp.len() >= 2
                        {
                            let arr_idx = cfg_f.func.params.iter().position(|p| p.val == wp[0].val);
                            let elem_idx = cfg_f.func.params.iter().position(|p| p.val == wp[1].val);
                            if let (Some(ai), Some(ei)) = (arr_idx, elem_idx) {
                                let pair = (ai, ei);
                                if !pairs.contains(&pair) {
                                    pairs.push(pair);
                                }
                            }
                        }
                    }
                }
            }
            cfg_f.param_encapsulates_pairs = pairs;
        }
    }

    fn populate_parameter_escape_summary(&self, funcs: Vec<CFGFunction>) -> Vec<CFGFunction> {
        let mut new_funcs: Vec<CFGFunction> = vec![];
        for cfg_func in funcs {
            let mut new_cfg = cfg_func.clone();
            for (idx, param) in new_cfg.func.params.iter().enumerate() {
                if param.ty != Some(TirType::Ptr) {
                    continue;
                }

                let seeds = HashSet::from([param.val]);
                let mut param_escapes_program = false;
                for b in &new_cfg.func.body {
                    for ins in &b.ins {
                        if let TIR::CallExternFunction(
                            _,
                            callee,
                            args,
                            _,
                            _,
                            doesnt_take_ownership,
                        ) = ins
                        {
                            for (arg_idx, arg) in args.iter().enumerate() {
                                let mut visited = HashSet::new();
                                if self.value_may_match_seed_via_phi(
                                    &new_cfg.func,
                                    arg.val,
                                    &seeds,
                                    &mut visited,
                                ) {
                                    if let Some(summary) =
                                        self.alias_detector.get_external_summary(callee.as_ref())
                                    {
                                        if summary.escaped_parameters.contains(&arg_idx) {
                                            param_escapes_program = true;
                                        }
                                    } else if !doesnt_take_ownership
                                        .get(arg_idx)
                                        .copied()
                                        .unwrap_or(false)
                                    {
                                        param_escapes_program = true;
                                    }
                                }
                            }
                        }
                    }
                }

                if param_escapes_program {
                    new_cfg.parameter_escapes.push(idx);
                }
            }
            new_cfg.parameter_escapes.sort_unstable();
            new_cfg.parameter_escapes.dedup();
            new_funcs.push(new_cfg);
        }
        return new_funcs;
    }
    /// Runs CTLA Analysis on the given Builder, returns a vec of functions containing the processed code, or an error.
    pub fn analyze(&mut self, builder: TirBuilder) -> Result<Vec<Function>, ToyError> {
        let analyze_start = std::time::Instant::now();
        let module_name = Driver::get_current_file_path()
            .and_then(|p| {
                std::path::Path::new(&p)
                    .file_stem()
                    .and_then(|s| s.to_str().map(|s| s.to_string()))
            })
            .unwrap_or_else(|| "module".to_string());
        let mut external_modules = self.alias_detector.external_modules.clone();
        self.builder = Rc::new(RefCell::new(builder));
        self.alias_detector = AliasAndEncapsulationTracker::new(&self.builder);
        // toy_malloc_struct copies a struct to the heap and returns the heap pointer.
        // The returned heap allocation captures all pointer values stored in the struct
        // (param 1), so the return value aliases param 1.
        external_modules
            .entry("__builtins__".to_string())
            .or_default()
            .push(FunctionSummary::new(
                "toy_malloc_struct".to_string(),
                vec![1],
                vec![],
                vec![],
                vec![],
                vec![],
            ));
        self.alias_detector.set_external_modules(external_modules);
        self.cfg_functions.clear();

        //build per-function CFG graphs
        {
            let mut builder = self.builder.borrow_mut();
            for f in &mut builder.funcs {
                let mut cfg_f = CFGFunction::new(f.to_owned());
                cfg_f.calc_cfg();
                self.cfg_functions.push(cfg_f);
            }
        }
        self.builder.borrow_mut().eliminate_trivial_phis();
        self.build_phi_index();
        self.alias_detector
            .populate_return_alias_parameter_summaries(&mut self.cfg_functions);
        self.alias_detector
            .populate_return_owned_fields(&mut self.cfg_functions);
        self.cfg_functions = self.populate_parameter_escape_summary(self.cfg_functions.clone());
        CTLA::populate_param_encapsulates_pairs(&mut self.cfg_functions);
        // Enforce disjoint single-slot ownership before per-allocation processing: a value read out
        // of an array and written back is borrowed in the new slot (its source slot owns it).
        self.mark_readback_writes_borrowed();
        // Same rule on the struct side: a value read out of a struct field is owned by that struct,
        // so storing it into a non-escaping array borrows the slot.
        self.mark_struct_field_writes_borrowed();
        // A parameter is caller-owned, so writing it as an element into a non-escaping local array
        // borrows the slot — the array (or a parent array that deep-frees it) must not reclaim the
        // caller's value. Closes the nested-literal `[[p1]]` double-free.
        self.mark_param_writes_borrowed();
        // Same idea, but where the store goes through an encapsulating wrapper (e.g. fuzz.write_arr):
        // route the call to a borrowed clone so the destination borrows the joined slot.
        self.mark_wrapper_writes_borrowed();
        // Where the destination must own (param/returned array), transfer ownership at runtime
        // instead: disown the source slot so the source can still deep-free its other elements.
        self.insert_transfer_disowns();
        // Same idea for a read-out element RETURNED directly: disown it so the local source array can
        // deep-free its surviving elements instead of shallow-freeing (which would leak them).
        self.insert_return_escape_disowns();
        // Same transfer on the struct side: a field read owned-written into an ESCAPING array means
        // the array took the value, so the struct disowns that field and stops freeing it.
        self.insert_struct_field_transfer_disowns();
        // Per-field struct ownership: instrument struct creation + field overwrites so a str/array
        // field is freed exactly once even when reassigned (init bitmap + eviction free-if-owned +
        // ownership update). Must run before allocation processing, which then suppresses the
        // now-handled eviction reads.
        self.instrument_struct_ownership();
        let mut unique_allocations = self.builder.borrow().detect_unique_heap_allocations();
        let mut insertion_points: Vec<(String, BlockId, ValueId, SSAValue, String)> = vec![];
        let len = unique_allocations.len();
        for (i, a) in unique_allocations.iter_mut().enumerate() {
            self.process_allocation(a, &mut insertion_points);
            print!(
                "process allocations for {i} completed, {:.2}%\r",
                (i as f64) / (len as f64) * 100.0
            );
            std::io::stdout().flush().unwrap();
        }
        //this is all terrible, but just clears the line
        print!(
            "                                                                                                    \r"
        );
        std::io::stdout().flush().unwrap();
        let dedup_set: HashSet<_> = insertion_points.into_iter().collect();
        insertion_points = dedup_set.into_iter().collect();

        let mut coalesced: HashMap<(String, BlockId, ValueId, String), (usize, SSAValue)> =
            HashMap::new();
        for (name, bid, idx, val, free_name) in insertion_points {
            let key = (name.clone(), bid, val.val, free_name.clone());
            if let Some((existing_idx, _)) = coalesced.get(&key) {
                if idx > *existing_idx {
                    coalesced.insert(key, (idx, val));
                }
            } else {
                coalesced.insert(key, (idx, val));
            }
        }
        insertion_points = coalesced
            .into_iter()
            .map(|((name, bid, _, free_name), (idx, val))| (name, bid, idx, val, free_name))
            .collect();

        let free_sort_rank = |free_name: &str| {
            if free_name == "toy_free_arr"
                || free_name == "toy_deep_free_arr"
            {
                1usize
            } else {
                0usize
            }
        };
        insertion_points.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| free_sort_rank(a.4.as_str()).cmp(&free_sort_rank(b.4.as_str())))
                .then_with(|| a.3.val.cmp(&b.3.val))
        });
        for (name, bid, vid, val, free_name) in insertion_points {
            if free_name == "toy_free_struct" {
                // A LOCAL struct (`P{..}` → toy_malloc_struct) has per-field runtime ownership, so
                // reclaim every str/array field gated on the runtime owned bit (covers reassigned
                // fields — a borrowed slot that became owned, or vice-versa).
                if let Some(heap_fields) = self.instrumented_struct_heap_fields(&name, val.val) {
                    let inserted = if heap_fields.is_empty() {
                        0
                    } else {
                        self.builder
                            .borrow_mut()
                            .splice_struct_owned_field_frees_before(
                                name.clone(),
                                bid,
                                vid,
                                val.clone(),
                                &heap_fields,
                            )
                    };
                    self.builder.borrow_mut().splice_free_before(
                        name,
                        bid,
                        vid + inserted,
                        val,
                        free_name,
                    );
                    continue;
                }
                // A call-returned struct may still have been instrumented in the callee, so its
                // field frees must also go through the runtime owned gate (which clears the bit so
                // toy_free_struct's field walk doesn't free them again). Extern structs have no
                // ownership entry and default to owned, keeping the static deep-free behavior.
                let owned_fields = self.get_return_owned_fields_for_alloc(&name, val.val);
                if !owned_fields.is_empty() {
                    let inserted = self
                        .builder
                        .borrow_mut()
                        .splice_struct_owned_field_frees_before(
                            name.clone(),
                            bid,
                            vid,
                            val.clone(),
                            &owned_fields,
                        );
                    // The struct free goes after the field frees
                    self.builder.borrow_mut().splice_free_before(
                        name,
                        bid,
                        vid + inserted,
                        val,
                        free_name,
                    );
                    continue;
                }
            }
            self.builder
                .borrow_mut()
                .splice_free_before(name, bid, vid, val, free_name);
        }
        let build_dir = Driver::get_build_dir();
        let mut summaries: Vec<FunctionSummary> = vec![];
        for func in &self.cfg_functions {
            summaries.push(FunctionSummary::new(
                *func.func.name.clone(),
                func.returns_alias_of_parameter.clone(),
                func.parameter_encapsulates.clone(),
                func.parameter_escapes.clone(),
                func.return_owned_fields.clone(),
                func.param_encapsulates_pairs.clone(),
            ));
        }

        let mut hasher = ahash::AHasher::default();
        use std::hash::Hasher;
        hasher.write(self.original_text.as_deref().unwrap_or("").as_bytes());
        let hash = format!("{:x}", hasher.finish());

        let schema = CTLASchema::new(CTLA_SCHEMA_VERSION, summaries, hash, module_name.clone());
        let serialized = serde_json::to_string(&schema).unwrap(); //should fix ?

        let _ = fs::create_dir_all(&build_dir);
        let res = fs::write(format!("{}/{}.ctla", build_dir, module_name), serialized);
        match res {
            Err(e) => {
                eprintln!(
                    "[ERROR] Could not write module {} with error {:?}",
                    module_name, e
                )
            }
            _ => {}
        };

        // A call returning an alias of its argument (e.g. read_rand) is not a fresh allocation, so
        // exclude these from the statistics entirely — they neither own memory nor escape anything.
        let real_allocations: Vec<&HeapAllocation> = unique_allocations
            .iter()
            .filter(|a| !self.allocation_is_returned_param_alias(a))
            .collect();
        let alloc_count = real_allocations.len() as u64;
        let alias_count: u64 = real_allocations.iter().map(|a| a.aliases.len() as u64).sum();
        let encap_count: u64 = real_allocations
            .iter()
            .map(|a| a.encapsulators.len() as u64)
            .sum();
        let mut escape_func_count = 0u64;
        let mut escape_mod_count = 0u64;
        let mut escape_prog_count = 0u64;
        for a in real_allocations {
            let is_param = {
                let builder = self.builder.borrow();
                builder
                    .funcs
                    .iter()
                    .find(|f| *f.name == *a.function)
                    .map(|f| f.params.iter().any(|p| p.val == a.alloc_ins.val))
                    .unwrap_or(false)
            };
            if is_param {
                escape_func_count += 1;
                continue;
            }
            match self.allocation_escapes(a) {
                EscapeType::EscapesFunction => escape_func_count += 1,
                EscapeType::EscapesModule => escape_mod_count += 1,
                EscapeType::EscapesProgram => escape_prog_count += 1,
                EscapeType::DoesNotEscape => {}
            }
        }
        let escape_func_pct = if alloc_count > 0 {
            escape_func_count as f64 / alloc_count as f64
        } else {
            0.0
        };
        let escape_mod_pct = if alloc_count > 0 {
            escape_mod_count as f64 / alloc_count as f64
        } else {
            0.0
        };
        let escape_prog_pct = if alloc_count > 0 {
            escape_prog_count as f64 / alloc_count as f64
        } else {
            0.0
        };
        self.stats = Some(CTLAStats {
            alloc_count,
            alias_count,
            encap_count,
            escape_func_pct,
            escape_mod_pct,
            fp_iters: self.alias_detector.total_fp_iters.get(),
            ctla_wallclock_ns: analyze_start.elapsed().as_nanos() as u64,
            escape_prog_pct: Some(escape_prog_pct),
            total_bytes: None,
            malloc_calls: None,
            lifetime_mean_ns: None,
            lifetime_median_ns: None,
            lifetime_min_ns: None,
            lifetime_max_ns: None,
            program_runtime_ns: None,
        });

        let mut out_funcs = self.builder.borrow().funcs.clone();
        self.emit_borrowed_wrapper_variants(&mut out_funcs);
        return Ok(out_funcs);
    }
}

#[cfg(test)]
mod tests;
