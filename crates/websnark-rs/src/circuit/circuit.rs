use std::collections::HashMap;

use ark_bn254::Fr;
use rustc_hash::FxHashMap;
use tracing::instrument;

use crate::{
    circom::{ast, parse_function},
    circuit::{CircuitError, Witness, layout::Layout, rt_ctx::RTCtx, value::Value},
};

/// CircomV1-compatible circuit definition.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Circuit {
    pub n_pub_inputs: usize,
    pub n_prv_inputs: usize,
    pub n_inputs: usize,
    pub n_outputs: usize,
    pub n_vars: usize,
    pub n_signals: usize,
    pub n_constants: usize,

    pub signal_name2_idx: FxHashMap<String, usize>,
    pub component_name2_idx: FxHashMap<String, usize>,

    pub signals: Vec<Signal>,
    pub components: Vec<Component>,

    pub templates: FxHashMap<String, String>,
    pub functions: FxHashMap<String, Function>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Signal {
    pub names: Vec<String>,
    #[serde(rename = "triggerComponents")]
    pub trigger_components: Vec<usize>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Component {
    pub name: String,
    pub template: String,
    pub params: FxHashMap<String, Value>,
    #[serde(rename = "inputSignals")]
    pub input_signals: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Function {
    pub params: Vec<String>,
    pub func: String,
}

/// A [`Circuit`] with its templates and functions parsed, ready to generate
/// witnesses.
#[derive(Debug, Clone)]
pub struct CompiledCircuit {
    pub(crate) circuit: Circuit,
    pub(crate) templates: FxHashMap<String, ast::Function>,
    pub(crate) functions: FxHashMap<String, ast::Function>,
    pub(crate) layout: Layout,
}

impl CompiledCircuit {
    /// Generate the witness for a given circuit and input signals. The `input_signals`
    /// map should contain the named input values for the circuit.
    ///
    /// # Errors
    /// Returns an error if the input signals are invalid, or if the witness
    /// cannot be generated.
    #[instrument(skip_all)]
    pub fn witness(&self, input_signals: HashMap<String, Value>) -> Result<Witness, CircuitError> {
        let mut ctx = RTCtx::new(self);
        ctx.set_signal("one", vec![], Fr::from(1u64))?;

        for (name, values) in input_signals {
            ctx.current_component = self.circuit.component_name2_idx.get("main").copied();
            iterate_selector(&mut ctx, &name, values, &mut Vec::new())?;
        }
        ctx.run()?;

        for i in 0..ctx.circuit.n_inputs {
            let idx = ctx.circuit.input_idx(i)?;
            if ctx.witness[idx].is_none() {
                let signal_name = ctx.circuit.signal_name(i)?;
                return Err(CircuitError::SignalNotAssigned(signal_name));
            }
        }

        for i in 0..ctx.witness.len() {
            if ctx.witness[i].is_none() {
                let signal_name = ctx.circuit.signals[i].names.join(",");
                return Err(CircuitError::SignalNotAssigned(signal_name));
            }
        }

        let output = ctx.witness[..ctx.circuit.n_vars]
            .iter()
            .map(|v| v.ok_or(CircuitError::SignalNotAssigned("unreachable".to_string())))
            .collect::<Result<Vec<Fr>, CircuitError>>()?;
        Ok(Witness::new(output))
    }
}

impl Circuit {
    /// Parses the circuit's templates and functions.
    ///
    /// Compile once, then call [`CompiledCircuit::witness`] for each set of
    /// inputs.
    ///
    /// # Errors
    /// Returns an error if a template or function fails to parse, or if a
    /// component's template is missing.
    #[instrument(skip_all)]
    pub fn compile(&self) -> Result<CompiledCircuit, CircuitError> {
        let templates = self
            .templates
            .iter()
            .map(|(name, src)| Ok((name.clone(), parse_function(src)?)))
            .collect::<Result<FxHashMap<_, _>, CircuitError>>()?;
        let functions = self
            .functions
            .iter()
            .map(|(name, f)| Ok((name.clone(), parse_function(&f.func)?)))
            .collect::<Result<_, CircuitError>>()?;
        if let Some(c) = self
            .components
            .iter()
            .find(|c| !templates.contains_key(&c.template))
        {
            return Err(CircuitError::TemplateNotDefined {
                template: c.template.clone(),
                component: c.name.clone(),
            });
        }
        Ok(CompiledCircuit {
            circuit: self.clone(),
            templates,
            functions,
            layout: Layout::build(self),
        })
    }

    /// Returns the index of the i-th input
    ///
    /// # Errors
    /// Returns an error if the input index is out of bounds
    fn input_idx(&self, i: usize) -> Result<usize, CircuitError> {
        if i >= self.n_inputs {
            return Err(CircuitError::InputIndexOutOfBounds(i, self.n_inputs));
        }
        Ok(self.n_outputs + 1 + i)
    }

    /// Returns the name of the i-th input signal
    ///
    /// # Errors
    /// Returns an error if the input index is out of bounds
    fn signal_name(&self, i: usize) -> Result<String, CircuitError> {
        let idx = self.input_idx(i)?;
        Ok(self.signals[idx].names.join(","))
    }
}

fn iterate_selector(
    ctx: &mut RTCtx,
    name: &str,
    values: Value,
    sels: &mut Vec<u32>,
) -> Result<(), CircuitError> {
    match values {
        Value::Fr(f) => ctx.set_signal(name, sels.clone(), f)?,
        Value::Array(arr) => {
            for (i, val) in arr.into_iter().enumerate() {
                #[allow(clippy::cast_possible_truncation)]
                sels.push(i as u32);
                iterate_selector(ctx, name, val, sels)?;
                sels.pop();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[tracing_test::traced_test]
    fn test_witness() {
        let circuit_data = include_str!("../testdata/withdraw.json");
        let circuit: Circuit = serde_json::from_str(circuit_data).unwrap();

        let input_signal_data = include_str!("../testdata/withdraw_input_signals.json");
        let input_signals: HashMap<String, Value> =
            serde_json::from_str(input_signal_data).unwrap();

        let expected_witness_data = include_str!("../testdata/witness.json");
        let expected_witness: Witness = serde_json::from_str(expected_witness_data).unwrap();

        let witness = circuit.compile().unwrap().witness(input_signals).unwrap();
        assert_eq!(witness, expected_witness);
    }

    #[test]
    #[tracing_test::traced_test]
    fn test_witness_postcard_roundtrip() {
        let circuit_data = include_str!("../testdata/withdraw.json");
        let circuit: Circuit = serde_json::from_str(circuit_data).unwrap();

        let bytes = postcard::to_stdvec(&circuit).unwrap();
        let circuit: Circuit = postcard::from_bytes(&bytes).unwrap();

        let input_signal_data = include_str!("../testdata/withdraw_input_signals.json");
        let input_signals: HashMap<String, Value> =
            serde_json::from_str(input_signal_data).unwrap();

        let expected_witness_data = include_str!("../testdata/witness.json");
        let expected_witness: Witness = serde_json::from_str(expected_witness_data).unwrap();

        let witness = circuit.compile().unwrap().witness(input_signals).unwrap();
        assert_eq!(witness, expected_witness);
    }

    /// A circuit with one component, `main`, with input `main.in` (witness
    /// index 1) and output `main.out` (index 2).
    fn single(template: &str, functions: &serde_json::Value) -> Circuit {
        serde_json::from_value(serde_json::json!({
            "nPubInputs": 1, "nPrvInputs": 0, "nInputs": 1, "nOutputs": 0,
            "nVars": 3, "nSignals": 3, "nConstants": 0,
            "signalName2Idx": {"one": 0, "main.in": 1, "main.out": 2},
            "componentName2Idx": {"main": 0},
            "signals": [
                {"names": ["one"], "triggerComponents": []},
                {"names": ["main.in"], "triggerComponents": [0]},
                {"names": ["main.out"], "triggerComponents": []},
            ],
            "components": [{"name": "main", "params": {}, "template": "Main", "inputSignals": 1}],
            "templates": {"Main": template},
            "functions": functions,
        }))
        .unwrap()
    }

    fn run(circuit: &Circuit, input: u64) -> Result<Witness, CircuitError> {
        let inputs = HashMap::from([("in".to_string(), Value::from(input))]);
        circuit.compile()?.witness(inputs)
    }

    /// Runs `template` with input 0 and returns the error message.
    fn error_of(template: &str) -> String {
        let circuit = single(template, &serde_json::json!({}));
        run(&circuit, 0).unwrap_err().to_string()
    }

    #[test]
    fn recursive_functions_run() {
        let sum = r#"function(ctx) {
            if (bigInt(ctx.getVar("n",[])).eq(bigInt(0))) {
                return 0;;
            }
            return bigInt(ctx.getVar("n",[])).add(bigInt(ctx.callFunction("sum", [
                bigInt(ctx.getVar("n",[])).add(__P__).sub(bigInt(1)).mod(__P__)
            ]))).mod(__P__);;
        }"#;
        let circuit = single(
            r#"function(ctx) { ctx.setSignal("out", [], ctx.callFunction("sum", [ctx.getSignal("in", [])])); }"#,
            &serde_json::json!({"sum": {"params": ["n"], "func": sum}}),
        );
        assert_eq!(run(&circuit, 100).unwrap()[2], Fr::from(5050u64));
    }

    #[test]
    fn division_by_zero_fails() {
        let err = error_of(
            r#"function(ctx) { ctx.setSignal("out", [], bigInt(1).div(bigInt(ctx.getSignal("in", [])))); }"#,
        );
        assert!(err.contains("division by zero"), "{err}");
    }

    #[test]
    fn modulus_other_than_p_fails() {
        let err = error_of(r#"function(ctx) { ctx.setSignal("out", [], bigInt(2).mod(7)); }"#);
        assert!(err.contains("modulus"), "{err}");
    }

    #[test]
    fn calling_unknown_function_fails() {
        let err =
            error_of(r#"function(ctx) { ctx.setSignal("out", [], ctx.callFunction("f", [])); }"#);
        assert!(err.contains("Function not defined: f"), "{err}");
    }

    #[test]
    fn unset_signal_fails() {
        let err = error_of("function(ctx) { }");
        assert!(err.contains("main.out"), "{err}");
    }

    #[test]
    fn missing_template_fails_to_compile() {
        let mut circuit = single("function(ctx) { }", &serde_json::json!({}));
        circuit.templates.clear();
        let err = circuit.compile().unwrap_err();
        assert!(
            matches!(err, CircuitError::TemplateNotDefined { .. }),
            "{err}"
        );
    }
}
