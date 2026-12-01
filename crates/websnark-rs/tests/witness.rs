//! Witness generation on small hand-written circuits.

use std::{collections::HashMap, fmt::Write};

use ark_bn254::Fr;
use serde_json::json;
use websnark_rs::circuit::{Circuit, CircuitError, Value, Witness};

/// A circuit with one component, `main`, whose template body is `template`.
/// It has input `main.in` (witness index 1) and output `main.out` (index 2).
fn single(template: &str) -> Circuit {
    single_with_functions(template, &json!({}))
}

fn single_with_functions(template: &str, functions: &serde_json::Value) -> Circuit {
    serde_json::from_value(json!({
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

/// A circuit where `main.in` feeds `main.c[0]`, and each `main.c[i].out` is
/// `main.c[i + 1].in`. Each component outputs its input plus one, and runs
/// from inside the previous one.
fn chain(n: usize) -> Circuit {
    let mut signal_names = serde_json::Map::new();
    signal_names.insert("one".into(), json!(0));
    signal_names.insert("main.in".into(), json!(1));
    signal_names.insert("main.c[0].in".into(), json!(1));
    let mut signals = vec![
        json!({"names": ["one"], "triggerComponents": []}),
        json!({"names": ["main.in", "main.c[0].in"], "triggerComponents": [0, 1]}),
    ];
    let mut component_names = serde_json::Map::new();
    component_names.insert("main".into(), json!(0));
    let mut components =
        vec![json!({"name": "main", "params": {}, "template": "Main", "inputSignals": 1})];
    for i in 0..n {
        let mut names = vec![format!("main.c[{i}].out")];
        let mut triggers = vec![];
        if i + 1 < n {
            names.push(format!("main.c[{}].in", i + 1));
            triggers.push(i + 2);
        }
        for name in &names {
            signal_names.insert(name.clone(), json!(i + 2));
        }
        signals.push(json!({"names": names, "triggerComponents": triggers}));
        component_names.insert(format!("main.c[{i}]"), json!(i + 1));
        components.push(json!({
            "name": format!("main.c[{i}]"), "params": {}, "template": "Pass", "inputSignals": 1
        }));
    }
    serde_json::from_value(json!({
        "nPubInputs": 1, "nPrvInputs": 0, "nInputs": 1, "nOutputs": 0,
        "nVars": n + 2, "nSignals": n + 2, "nConstants": 0,
        "signalName2Idx": signal_names,
        "componentName2Idx": component_names,
        "signals": signals,
        "components": components,
        "templates": {
            "Main": "function(ctx) {}",
            "Pass": r#"function(ctx) {
                ctx.setSignal("out", [], bigInt(ctx.getSignal("in", [])).add(bigInt("1")).mod(__P__));
            }"#,
        },
        "functions": {},
    }))
    .unwrap()
}

/// A circuit whose `main` component has the given input signal names (after
/// `main.`), each copied to `main.out<k>`. `extra_components` are added after
/// `main`.
fn copy_inputs(inputs: &[&str], extra_components: &serde_json::Value) -> Circuit {
    let n = inputs.len();
    let mut signal_names = serde_json::Map::new();
    signal_names.insert("one".into(), json!(0));
    let mut signals = vec![json!({"names": ["one"], "triggerComponents": []})];
    for (k, name) in inputs.iter().enumerate() {
        signal_names.insert(format!("main.{name}"), json!(1 + k));
        signals.push(json!({"names": [format!("main.{name}")], "triggerComponents": [0]}));
    }
    let mut body = String::new();
    for (k, name) in inputs.iter().enumerate() {
        signal_names.insert(format!("main.out{k}"), json!(1 + n + k));
        signals.push(json!({"names": [format!("main.out{k}")], "triggerComponents": []}));
        let (base, sels) = name
            .split_once('[')
            .map_or((*name, String::new()), |(b, rest)| {
                (b, rest.trim_end_matches(']').replace("][", ","))
            });
        writeln!(
            body,
            r#"ctx.setSignal("out{k}", [], ctx.getSignal("{base}", [{sels}]));"#
        )
        .unwrap();
    }

    let mut component_names = serde_json::Map::new();
    component_names.insert("main".into(), json!(0));
    let mut components =
        vec![json!({"name": "main", "params": {}, "template": "Main", "inputSignals": n})];
    for (i, c) in extra_components.as_array().unwrap().iter().enumerate() {
        component_names.insert(c["name"].as_str().unwrap().to_string(), json!(i + 1));
        components.push(c.clone());
    }
    serde_json::from_value(json!({
        "nPubInputs": n, "nPrvInputs": 0, "nInputs": n, "nOutputs": 0,
        "nVars": 1 + 2 * n, "nSignals": 1 + 2 * n, "nConstants": 0,
        "signalName2Idx": signal_names,
        "componentName2Idx": component_names,
        "signals": signals,
        "components": components,
        "templates": {"Main": format!("function(ctx) {{\n{body}}}")},
        "functions": {},
    }))
    .unwrap()
}

fn run(circuit: &Circuit, input: u64) -> Result<Witness, CircuitError> {
    let inputs = HashMap::from([("in".to_string(), Value::from(input))]);
    circuit.compile()?.witness(inputs)
}

/// Runs `template` in [`single`] with input 0 and returns the error message.
fn error_of(template: &str) -> String {
    run(&single(template), 0).unwrap_err().to_string()
}

/// Runs `f` on a thread with a `size`-byte stack.
fn with_stack<T: Send + 'static>(size: usize, f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(size)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

const SMALL_STACK: usize = 256 * 1024;

#[test]
fn deep_component_chain_runs_on_small_stack() {
    let n = 100_000;
    let witness = with_stack(SMALL_STACK, move || run(&chain(n), 5).unwrap());
    assert_eq!(witness.len(), n + 2);
    for (k, w) in witness.iter().enumerate().skip(1) {
        assert_eq!(*w, Fr::from(4 + k as u64), "signal {k}");
    }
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
    let circuit = single_with_functions(
        r#"function(ctx) { ctx.setSignal("out", [], ctx.callFunction("sum", [ctx.getSignal("in", [])])); }"#,
        &json!({"sum": {"params": ["n"], "func": sum}}),
    );
    let n = 100u64;
    assert_eq!(run(&circuit, n).unwrap()[2], Fr::from(n * (n + 1) / 2));
}

#[test]
fn functions_take_array_arguments() {
    let total = r#"function(ctx) {
        ctx.setVar("s", [], "0");
        for (ctx.setVar("i", [], "0"); bigInt(ctx.getVar("i",[])).lt(bigInt("3")); ctx.setVar("i", [], bigInt(ctx.getVar("i",[])).add(bigInt("1")).mod(__P__))) {
            ctx.setVar("s", [], bigInt(ctx.getVar("s",[])).add(bigInt(ctx.getVar("a",[ctx.getVar("i",[])]))).mod(__P__));
        }
        return ctx.getVar("s",[]);;
    }"#;
    let circuit = single_with_functions(
        r#"function(ctx) {
            ctx.setVar("xs", [], ["1", ctx.getSignal("in", []), "10"]);
            ctx.setSignal("out", [], ctx.callFunction("total", [ctx.getVar("xs",[])]));
        }"#,
        &json!({"total": {"params": ["a"], "func": total}}),
    );
    assert_eq!(run(&circuit, 7).unwrap()[2], Fr::from(18u64));
}

#[test]
fn long_method_chains_run() {
    let n = 200;
    let template = format!(
        r#"function(ctx) {{ ctx.setSignal("out", [], ctx.getSignal("in", []){}); }}"#,
        ".add(1)".repeat(n)
    );
    assert_eq!(run(&single(&template), 5).unwrap()[2], Fr::from(205u64));
}

#[test]
fn long_else_if_chains_run() {
    let n: u64 = 200;
    let mut arms = String::new();
    for i in 1..n {
        write!(
            arms,
            r#" else if (bigInt(ctx.getSignal("in", [])).eq(bigInt({i}))) {{ ctx.setSignal("out", [], {}); }}"#,
            i * 3
        )
        .unwrap();
    }
    let circuit = single(&format!(
        r#"function(ctx) {{ if (0) {{ }}{arms} else {{ ctx.setSignal("out", [], 1); }} }}"#
    ));
    for (input, expected) in [(123, 369), (n, 1)] {
        assert_eq!(
            run(&circuit, input).unwrap()[2],
            Fr::from(expected),
            "in = {input}"
        );
    }
}

#[test]
fn integer_operations_follow_bigint_semantics() {
    // (p - 1) >> 250 = 12, (7 << 3) & 12 = 8, 17 / 5 = 3.
    let circuit = single(
        r#"function(ctx) { ctx.setSignal("out", [], bigInt(bigInt("21888242871839275222246405745257275088548364400416034343698204186575808495616").shr(250)).add(bigInt(bigInt(7).shl(3)).and(bigInt(12))).add(bigInt(17).div(5)).and(__MASK__)); }"#,
    );
    assert_eq!(run(&circuit, 0).unwrap()[2], Fr::from(23u64));
}

#[test]
fn inverse_of_zero_fails() {
    let err = error_of(
        r#"function(ctx) { ctx.setSignal("out", [], bigInt(ctx.getSignal("in", [])).inverse(__P__)); }"#,
    );
    assert!(err.contains("inverse"), "{err}");
}

#[test]
fn division_by_zero_fails() {
    let err = error_of(
        r#"function(ctx) { ctx.setSignal("out", [], bigInt(1).div(bigInt(ctx.getSignal("in", [])))); }"#,
    );
    assert!(err.contains("division by zero"), "{err}");
}

#[test]
fn setting_unknown_signal_fails() {
    let err = error_of(r#"function(ctx) { ctx.setSignal("nope", [], 1); }"#);
    assert!(err.contains("main.nope"), "{err}");
}

#[test]
fn reading_undefined_variable_fails() {
    let err = error_of(r#"function(ctx) { ctx.setSignal("out", [], ctx.getVar("x",[])); }"#);
    assert!(err.contains("Variable not defined: x"), "{err}");
}

#[test]
fn calling_unknown_function_fails() {
    let err = error_of(r#"function(ctx) { ctx.setSignal("out", [], ctx.callFunction("f", [])); }"#);
    assert!(err.contains("Function not defined: f"), "{err}");
}

#[test]
fn failed_assert_reports_location() {
    let err = error_of(r#"function(ctx) { ctx.assert(1, 2, "here"); }"#);
    assert!(err.contains("here"), "{err}");
}

#[test]
fn unset_signal_fails() {
    let err = error_of("function(ctx) { }");
    assert!(err.contains("main.out"), "{err}");
}

#[test]
fn modulus_other_than_p_fails() {
    let err = error_of(r#"function(ctx) { ctx.setSignal("out", [], bigInt(2).mod(7)); }"#);
    assert!(err.contains("modulus"), "{err}");
}

#[test]
fn signals_without_dense_arrays_resolve() {
    // Very sparse, more than 8 selectors, and mixed dimensionality.
    let names = [
        "s[100000000]",
        "d[0][0][0][0][0][0][0][0][1]",
        "m[0]",
        "m[1][0]",
    ];
    let inputs = names
        .iter()
        .zip(10u64..)
        .map(|(n, v)| ((*n).to_string(), Value::from(v)))
        .collect();
    let witness = copy_inputs(&names, &json!([]))
        .compile()
        .unwrap()
        .witness(inputs)
        .unwrap();
    let outputs: Vec<_> = (10u64..14).map(Fr::from).collect();
    assert_eq!(&witness[5..9], &outputs[..]);
}

#[test]
fn input_keys_may_include_selectors() {
    let circuit = copy_inputs(&["a[0]", "a[1]"], &json!([]));
    let inputs = HashMap::from([
        ("a[0]".to_string(), Value::from(3u64)),
        ("a[1]".to_string(), Value::from(4u64)),
    ]);
    let witness = circuit.compile().unwrap().witness(inputs).unwrap();
    assert_eq!(&witness[3..5], &[Fr::from(3u64), Fr::from(4u64)]);
}

#[test]
fn array_inputs_set_each_element() {
    let circuit = copy_inputs(&["a[0]", "a[1]"], &json!([]));
    let value = Value::Array(vec![Value::from(6u64), Value::from(7u64)]);
    let inputs = HashMap::from([("a".to_string(), value)]);
    let witness = circuit.compile().unwrap().witness(inputs).unwrap();
    assert_eq!(&witness[3..5], &[Fr::from(6u64), Fr::from(7u64)]);
}

#[test]
fn unknown_input_without_values_is_ignored() {
    let circuit = copy_inputs(&["b"], &json!([]));
    let inputs = HashMap::from([
        ("b".to_string(), Value::from(5u64)),
        ("unused".to_string(), Value::Array(vec![])),
    ]);
    assert!(circuit.compile().unwrap().witness(inputs).is_ok());
}

#[test]
fn unknown_input_fails() {
    let circuit = copy_inputs(&["b"], &json!([]));
    let inputs = HashMap::from([("nope".to_string(), Value::from(1u64))]);
    let err = circuit.compile().unwrap().witness(inputs).unwrap_err();
    assert!(err.to_string().contains("main.nope"), "{err}");
}

#[test]
fn missing_template_fails_to_compile() {
    let components =
        json!([{"name": "main.z", "params": {}, "template": "Missing", "inputSignals": 1}]);
    let err = copy_inputs(&["b"], &components).compile().unwrap_err();
    assert!(
        err.to_string().contains("Template not defined: Missing"),
        "{err}"
    );
}
