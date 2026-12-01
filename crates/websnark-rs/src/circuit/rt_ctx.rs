use std::fmt::Write;

use ark_bn254::Fr;
use ark_ff::{AdditiveGroup, Field};
use rustc_hash::FxHashMap;
use tracing::debug;

use crate::{
    circom::ast::Function,
    circuit::{
        CircuitError,
        circuit::{Circuit, CompiledCircuit},
        interpreter::execute_function,
        layout::Layout,
        value::{Value, ValueError, fr_to_u32},
    },
};

/// Runtime context for witness generation.
///
/// Manages the circuit, current witness values, variable scopes, and component
/// triggering logic.  Based on snarkjs's `src/calculateWitness.js::RTCtx` class.
///
/// Unlike snarkjs, setting a signal doesn't run the components it completes
/// right away. They are queued and run one at a time by [`RTCtx::run`], so
/// deep chains of components don't nest on the stack.
pub struct RTCtx<'a> {
    pub circuit: &'a Circuit,
    pub witness: Vec<Option<Fr>>,
    pub not_init_signals: Vec<i64>,
    pub current_component: Option<usize>,

    scopes: Vec<FxHashMap<String, Value>>,

    /// Components ready to run.
    ready: Vec<usize>,
    /// Components waiting for each unset signal.
    waiting: FxHashMap<usize, Vec<usize>>,
    /// Recent inversions, indexed by the low bits of the input. Templates
    /// often invert the same constant in every instance: circomlib's
    /// `MontgomeryAdd` computes `1 / (a - d)` from fixed curve parameters.
    inverses: Box<[(Fr, Fr)]>,
    /// Recent conversions of field elements to integers, indexed by the low
    /// bits of the input; `u64::MAX` marks values of `2^32` or more. Selectors
    /// and loop bounds are small values that recur constantly, and each
    /// conversion otherwise needs a Montgomery reduction.
    integers: Box<[(Fr, u64)]>,

    layout: &'a Layout,
    templates: &'a FxHashMap<String, Function>,
    functions: &'a FxHashMap<String, Function>,
}

/// Why a component's run stopped early.
pub enum Stop {
    /// The run read this unset signal.
    Blocked(usize),
    Error(CircuitError),
}

/// The caller's scope, saved while a triggered component executes.
struct SavedScope {
    scopes: Vec<FxHashMap<String, Value>>,
    component: Option<usize>,
}

impl<'a> RTCtx<'a> {
    pub fn new(compiled: &'a CompiledCircuit) -> Self {
        let circuit = &compiled.circuit;
        let n_signals = circuit.n_signals;
        #[allow(clippy::cast_possible_wrap)]
        let not_init_signals: Vec<i64> = circuit
            .components
            .iter()
            .map(|c| c.input_signals as i64)
            .collect();
        let ready = (0..not_init_signals.len())
            .filter(|&c| not_init_signals[c] == 0)
            .collect();

        Self {
            circuit,
            witness: vec![None; n_signals],
            not_init_signals,
            current_component: None,
            scopes: vec![FxHashMap::default()],
            ready,
            waiting: FxHashMap::default(),
            inverses: vec![(Fr::ONE, Fr::ONE); 64].into_boxed_slice(),
            integers: vec![(Fr::ZERO, 0); 512].into_boxed_slice(),
            layout: &compiled.layout,
            templates: &compiled.templates,
            functions: &compiled.functions,
        }
    }

    pub fn set_signal(
        &mut self,
        name: &str,
        selectors: Vec<u32>,
        value: Fr,
    ) -> Result<(), CircuitError> {
        let s_id = self.signal_id(name, selectors)?;
        self.set_signal_full(s_id, value);
        Ok(())
    }

    pub fn get_signal(&self, name: &str, selectors: Vec<u32>) -> Result<Fr, Stop> {
        let s_id = self.signal_id(name, selectors)?;
        self.get_signal_full(s_id)
    }

    pub fn set_pin(
        &mut self,
        component_name: &str,
        component_sels: Vec<u32>,
        signal_name: &str,
        signal_sels: Vec<u32>,
        value: Fr,
    ) -> Result<(), CircuitError> {
        let s_id = self.pin_id(component_name, component_sels, signal_name, signal_sels)?;
        self.set_signal_full(s_id, value);
        Ok(())
    }

    pub fn get_pin(
        &self,
        component_name: &str,
        component_sels: Vec<u32>,
        signal_name: &str,
        signal_sels: Vec<u32>,
    ) -> Result<Fr, Stop> {
        let s_id = self.pin_id(component_name, component_sels, signal_name, signal_sels)?;
        self.get_signal_full(s_id)
    }

    pub fn set_var(
        &mut self,
        name: &str,
        selectors: &[u32],
        value: Value,
    ) -> Result<Value, CircuitError> {
        let scope = self
            .scopes
            .last_mut()
            .ok_or(CircuitError::RuntimeError("No active scope".to_string()))?;

        if selectors.is_empty() {
            scope.insert(name.to_string(), value.clone());
            return Ok(value);
        }

        let entry = scope
            .entry(name.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Value::Array(arr) = entry else {
            return Err(CircuitError::RuntimeError(format!(
                "Variable is not an array: {name}"
            )));
        };
        set_var_array(arr, selectors, value.clone());
        Ok(value)
    }

    pub fn get_var(&self, name: &str, selectors: &[u32]) -> Result<Value, CircuitError> {
        for scope in self.scopes.iter().rev() {
            if let Some(v) = scope.get(name) {
                return select(v, selectors).cloned();
            }
        }
        Err(CircuitError::RuntimeError(format!(
            "Variable not defined: {name}"
        )))
    }

    /// Calls function `name` in a fresh scope holding only its arguments.
    pub fn call_function(&mut self, name: &str, args: &[Value]) -> Result<Value, Stop> {
        let (Some(func), Some(def)) = (self.functions.get(name), self.circuit.functions.get(name))
        else {
            return Err(CircuitError::RuntimeError(format!("Function not defined: {name}")).into());
        };
        let first_scope = self.scopes.first().cloned().unwrap_or_default();
        let params = def
            .params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect();
        let caller_scopes = std::mem::replace(&mut self.scopes, vec![first_scope, params]);
        let result = execute_function(self, func);
        self.scopes = caller_scopes;
        result
    }

    /// Runs queued components until none are left.
    ///
    /// A component that reads a signal that isn't set yet stops, and runs
    /// again from the start once that signal is set. Re-running is safe: a
    /// component's only effects are setting signals, to the same values each
    /// time, and queueing other components.
    pub fn run(&mut self) -> Result<(), CircuitError> {
        while let Some(c) = self.ready.pop() {
            match self.trigger_component(c) {
                Ok(()) => {}
                Err(Stop::Blocked(s)) => self.waiting.entry(s).or_default().push(c),
                Err(Stop::Error(e)) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn trigger_component(&mut self, c: usize) -> Result<(), Stop> {
        let (func, saved) = self.enter_component(c)?;
        let result = execute_function(self, func);
        self.exit_component(c, saved);
        result.map(|_| ())
    }

    /// Enters component `c`'s scope, returning its template and the caller's
    /// scope to pass to `exit_component`.
    fn enter_component(&mut self, c: usize) -> Result<(&'a Function, SavedScope), CircuitError> {
        debug!("component triggered: {}", self.circuit.components[c].name);

        let component = &self.circuit.components[c];
        let func = self.templates.get(&component.template).ok_or_else(|| {
            CircuitError::RuntimeError(format!(
                "Template not defined: {} for component {}",
                component.template, component.name
            ))
        })?;

        // Push new scope for this component
        let first_scope = self.scopes.first().cloned().unwrap_or_default();
        let new_scope = vec![first_scope, component.params.clone()];
        let saved = SavedScope {
            scopes: std::mem::replace(&mut self.scopes, new_scope),
            component: self.current_component.replace(c),
        };
        Ok((func, saved))
    }

    /// Restores the caller's scope after component `c` finishes.
    fn exit_component(&mut self, c: usize, saved: SavedScope) {
        self.scopes = saved.scopes;
        self.current_component = saved.component;
        debug!("component finished: {}", self.circuit.components[c].name);
    }

    /// Witness index of signal `name[selectors]` of the current component.
    fn signal_id(&self, name: &str, selectors: Vec<u32>) -> Result<usize, CircuitError> {
        let found = self
            .current_component
            .and_then(|c| self.layout.signal(c, name, &selectors));
        match found {
            Some(s_id) => Ok(s_id),
            None => self.signal_idx(&self.build_signal_name(name, selectors)?),
        }
    }

    /// Witness index of signal `signal_name[signal_sels]` of sub-component
    /// `component_name[component_sels]`.
    fn pin_id(
        &self,
        component_name: &str,
        component_sels: Vec<u32>,
        signal_name: &str,
        signal_sels: Vec<u32>,
    ) -> Result<usize, CircuitError> {
        let found = self
            .current_component
            .and_then(|c| self.layout.component(c, component_name, &component_sels))
            .and_then(|sub| self.layout.signal(sub, signal_name, &signal_sels));
        match found {
            Some(s_id) => Ok(s_id),
            None => self.signal_idx(&self.build_pin_name(
                component_name,
                component_sels,
                signal_name,
                signal_sels,
            )?),
        }
    }

    fn build_signal_name(&self, name: &str, selectors: Vec<u32>) -> Result<String, CircuitError> {
        let mut s = if let Some(current) = self.current_component {
            let current = &self.circuit.components[current].name;
            format!("{current}.{name}")
        } else {
            name.to_string()
        };
        append_selectors(&mut s, selectors)?;
        Ok(s)
    }

    fn build_pin_name(
        &self,
        component_name: &str,
        component_sels: Vec<u32>,
        signal_name: &str,
        signal_sels: Vec<u32>,
    ) -> Result<String, CircuitError> {
        let mut s = if component_name == "one" {
            "one".to_string()
        } else if let Some(current) = self.current_component {
            let current = &self.circuit.components[current].name;
            format!("{current}.{component_name}")
        } else {
            component_name.to_string()
        };
        append_selectors(&mut s, component_sels)?;
        s.push('.');
        s.push_str(signal_name);
        append_selectors(&mut s, signal_sels)?;
        Ok(s)
    }

    fn signal_idx(&self, full: &str) -> Result<usize, CircuitError> {
        if let Some(&idx) = self.circuit.signal_name2_idx.get(full) {
            return Ok(idx);
        }
        full.parse::<usize>()
            .map_err(|_| CircuitError::RuntimeError(format!("Signal not found: {full}")))
    }

    fn get_signal_full(&self, s_id: usize) -> Result<Fr, Stop> {
        self.witness[s_id].ok_or(Stop::Blocked(s_id))
    }

    fn set_signal_full(&mut self, s_id: usize, value: Fr) {
        let first_init = self.witness[s_id].is_none();
        self.witness[s_id] = Some(value);

        if first_init {
            for &c in &self.circuit.signals[s_id].trigger_components {
                self.not_init_signals[c] -= 1;
                if self.not_init_signals[c] == 0 {
                    self.ready.push(c);
                }
            }
            if let Some(waiting) = self.waiting.remove(&s_id) {
                self.ready.extend(waiting);
            }
        }
    }

    /// Returns `1 / f`, memoizing recent results.
    pub fn inverse(&mut self, f: Fr) -> Result<Fr, CircuitError> {
        #[expect(clippy::cast_possible_truncation, reason = "reduced modulo the length")]
        let slot = (f.0.0[0] % self.inverses.len() as u64) as usize;
        let entry = &mut self.inverses[slot];
        if entry.0 != f {
            *entry = (f, f.inverse().ok_or(CircuitError::InvalidInverse)?);
        }
        Ok(entry.1)
    }

    /// Returns `f` as an integer if it is below `2^32`, memoizing recent
    /// results.
    pub fn small(&mut self, f: Fr) -> Option<u32> {
        let limbs = &f.0.0;
        #[expect(clippy::cast_possible_truncation, reason = "reduced modulo the length")]
        let slot = ((limbs[0] ^ (limbs[0] >> 32) ^ limbs[1]) % self.integers.len() as u64) as usize;
        let entry = &mut self.integers[slot];
        if entry.0 != f {
            *entry = (f, fr_to_u32(f).map_or(u64::MAX, u64::from));
        }
        u32::try_from(entry.1).ok()
    }

    #[allow(clippy::unused_self)]
    pub fn assert_eq(&self, a: &Fr, b: &Fr, err: &str) -> Result<(), CircuitError> {
        if a != b {
            return Err(CircuitError::AssertionFailed(
                Box::new(*a),
                Box::new(*b),
                err.to_string(),
            ));
        }
        Ok(())
    }
}

impl<E: Into<CircuitError>> From<E> for Stop {
    fn from(e: E) -> Self {
        Stop::Error(e.into())
    }
}

fn set_var_array(a: &mut Vec<Value>, sels: &[u32], value: Value) {
    let idx = sels[0] as usize;
    while a.len() <= idx {
        a.push(0u64.into());
    }
    if sels.len() == 1 {
        a[idx] = value;
        return;
    }
    if !matches!(a[idx], Value::Array(_)) {
        a[idx] = Value::Array(Vec::new());
    }
    let Value::Array(nested) = &mut a[idx] else {
        unreachable!()
    };
    set_var_array(nested, &sels[1..], value);
}

fn select<'a>(a: &'a Value, sels: &[u32]) -> Result<&'a Value, CircuitError> {
    if sels.is_empty() {
        return Ok(a);
    }
    let Value::Array(arr) = a else {
        return Err(CircuitError::ValueError(ValueError::ExpectedArray));
    };
    let idx = sels[0] as usize;
    let next = arr
        .get(idx)
        .ok_or(CircuitError::ValueError(ValueError::ValueOutOfRange))?;
    select(next, &sels[1..])
}

fn append_selectors(out: &mut String, selectors: Vec<u32>) -> Result<(), CircuitError> {
    for s in selectors {
        write!(out, "[{s}]")
            .map_err(|e| CircuitError::RuntimeError(format!("Failed to build signal name: {e}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn circuit() -> CompiledCircuit {
        let data = include_str!("../testdata/withdraw.json");
        let circuit: Circuit = serde_json::from_str(data).unwrap();
        circuit.compile().unwrap()
    }

    fn num(n: u64) -> Value {
        Value::from(n)
    }

    #[test]
    fn full_name_signal() {
        let c = circuit();
        let mut ctx = RTCtx::new(&c);

        ctx.current_component = Some(c.circuit.component_name2_idx["main"]);
        assert_eq!(ctx.build_signal_name("root", vec![]).unwrap(), "main.root");
        assert_eq!(
            ctx.build_signal_name("out", vec![3]).unwrap(),
            "main.out[3]"
        );
        assert_eq!(
            ctx.build_signal_name("x", vec![1, 2]).unwrap(),
            "main.x[1][2]"
        );
    }

    #[test]
    fn full_name_pin() {
        let c = circuit();
        let mut ctx = RTCtx::new(&c);

        ctx.current_component = Some(c.circuit.component_name2_idx["main"]);
        assert_eq!(
            ctx.build_pin_name("one", vec![], "x", vec![]).unwrap(),
            "one.x"
        );
        assert_eq!(
            ctx.build_pin_name("hasher", vec![], "in", vec![5]).unwrap(),
            "main.hasher.in[5]"
        );
    }

    #[test]
    fn set_one_signal_and_get_back() {
        let c = circuit();
        let mut ctx = RTCtx::new(&c);

        ctx.set_signal("one", vec![], Fr::from(1u64)).unwrap();
        assert_eq!(ctx.get_signal("one", vec![]).ok(), Some(Fr::from(1u64)));
    }

    #[test]
    fn not_init_signals_starts_at_input_count() {
        let c = circuit();
        let ctx = RTCtx::new(&c);

        assert_eq!(
            ctx.not_init_signals[0],
            i64::try_from(ctx.circuit.components[0].input_signals).unwrap(),
        );
    }

    #[test]
    fn set_get_var_scalar() {
        let c = circuit();
        let mut ctx = RTCtx::new(&c);

        ctx.set_var("x", &[], num(42)).unwrap();
        assert_eq!(ctx.get_var("x", &[]).unwrap(), num(42));
    }

    #[test]
    fn set_get_var_indexed() {
        let c = circuit();
        let mut ctx = RTCtx::new(&c);

        ctx.set_var("x", &[2], num(7)).unwrap();
        assert_eq!(ctx.get_var("x", &[2]).unwrap(), num(7));
        assert_eq!(ctx.get_var("x", &[0]).unwrap(), num(0));
        assert_eq!(ctx.get_var("x", &[1]).unwrap(), num(0));
    }

    #[test]
    fn set_get_var_nested() {
        let c = circuit();
        let mut ctx = RTCtx::new(&c);

        ctx.set_var("x", &[1, 2], num(9)).unwrap();
        assert_eq!(ctx.get_var("x", &[1, 2]).unwrap(), num(9));
        assert_eq!(
            ctx.get_var("x", &[]).unwrap(),
            Value::Array(vec![num(0), Value::Array(vec![num(0), num(0), num(9)]),])
        );
    }

    #[test]
    fn get_var_falls_back_to_outer_scope() {
        let c = circuit();
        let mut ctx = RTCtx::new(&c);

        ctx.set_var("x", &[], num(5)).unwrap();
        ctx.scopes.push(FxHashMap::default());
        assert_eq!(ctx.get_var("x", &[]).unwrap(), num(5));
    }

    #[test]
    fn set_var_shadows_outer_scope() {
        let c = circuit();
        let mut ctx = RTCtx::new(&c);

        ctx.set_var("x", &[], num(5)).unwrap();
        ctx.scopes.push(FxHashMap::default());
        ctx.set_var("x", &[], num(10)).unwrap();
        assert_eq!(ctx.get_var("x", &[]).unwrap(), num(10));
        ctx.scopes.pop();
        assert_eq!(ctx.get_var("x", &[]).unwrap(), num(5));
    }

    #[test]
    fn get_var_undefined_errors() {
        let c = circuit();
        let ctx = RTCtx::new(&c);

        assert!(ctx.get_var("nope", &[]).is_err());
    }
}
