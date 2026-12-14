//! Decision interface for the POC layer: the ops a gate may call over the
//! AGIOS wire protocol, and the daemon entry point that serves them.

use crate::agios_wire::{self, decode, wire_struct, ToWire, Value, WireSchema};
use crate::PolicyCompiler;

pub const LAYER: &str = env!("CARGO_PKG_NAME");

/// Request body for the `compile` op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompileRequest {
    pub policy: String,
}
wire_struct!(CompileRequest { policy: String });

const OPS: &[(&str, &str, &str)] = &[
    ("describe", "null", "description"),
    ("compile", "CompileRequest", "CompilationResult"),
];

/// What the protocol enforces for this layer. Each decision op's verdict:
/// where it sits in the result, and the one value that approves.
/// The layer keeps state between calls, so every request must name the
/// epoch it was made for.
const RULES: agios_wire::Rules = agios_wire::Rules {
    verdicts: &[
        ("compile", "verdict", "\"Pass\""),
    ],
    epoch_bound: true,
};

pub(crate) struct State {
    compiler: PolicyCompiler,
}

impl State {
    pub(crate) fn new() -> Self {
        Self { compiler: PolicyCompiler::new() }
    }
}

pub(crate) fn handle(state: &mut State, op: &str, request: &Value) -> Result<Value, String> {
    match op {
        "describe" => {
            decode::<()>(op, request)?;
            let mut schemas = crate::wire_impls::wire_schemas();
            schemas.push(CompileRequest::wire_schema());
            Ok(agios_wire::describe(LAYER, OPS, schemas))
        }
        "compile" => {
            let req: CompileRequest = decode(op, request)?;
            Ok(state.compiler.compile(&req.policy).to_wire())
        }
        _ => Err(format!("unknown op `{}`", op)),
    }
}

/// Runs the layer process. With AGIOS_GATE_TOKEN set it serves decisions on
/// a loopback endpoint announced to aigosd; without it no interface starts.
pub fn run() -> ! {
    println!("{} layer running...", LAYER);
    match agios_wire::token_from_env() {
        Some(token) => {
            let mut state = State::new();
            if let Err(error) = agios_wire::serve_rules(LAYER, token, RULES, move |op, request| handle(&mut state, op, request)) {
                // serve() retries its listener; it never ends while the layer can serve.
                eprintln!("{} decision interface stopped: {}", LAYER, error);
            }
        }
        None => eprintln!(
            "{} decision interface disabled: {} must hold at least {} bytes",
            LAYER,
            agios_wire::TOKEN_ENV,
            agios_wire::MIN_TOKEN_BYTES
        ),
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}

#[cfg(test)]
mod interface_tests {
    use super::*;
    use crate::agios_wire::{call, obj, parse, serve_on};
    use std::net::TcpListener;

    const TOKEN: &[u8] = b"pilot-token-0123456789abcdefghijkl";
    // The passing policy from tests/test_compiler.rs::test_single_clause_compiles.
    const POLICY: &str = "All actions must be logged by SYSTEM.";

    #[test]
    fn compile_op_returns_exactly_the_compiler_result() {
        let mut state = State::new();
        let request = obj(vec![("policy", Value::Str(POLICY.to_string()))]);
        let out = handle(&mut state, "compile", &request).expect("compile");
        assert_eq!(out, PolicyCompiler::new().compile(POLICY).to_wire());
        assert_eq!(out.get("verdict"), Some(&Value::Str("Pass".to_string())));
        let failing = handle(&mut state, "compile", &obj(vec![("policy", Value::Str(String::new()))])).unwrap();
        assert_eq!(failing.get("verdict"), Some(&Value::Str("Fail".to_string())));
    }

    #[test]
    fn unknown_ops_and_malformed_requests_are_refused() {
        let mut state = State::new();
        assert!(handle(&mut state, "evaluate", &Value::Null).unwrap_err().contains("unknown op"));
        let extra = parse(r#"{"policy":"x","override":true}"#).unwrap();
        assert!(handle(&mut state, "compile", &extra).unwrap_err().contains("unknown field `override`"));
        assert!(handle(&mut state, "compile", &Value::Null).is_err());
    }

    #[test]
    fn describe_lists_ops_and_wire_types() {
        let out = handle(&mut State::new(), "describe", &Value::Null).expect("describe");
        assert_eq!(out.get("layer"), Some(&Value::Str("poc".to_string())));
        let text = agios_wire::to_json(&out);
        assert!(text.contains("CompileRequest") && text.contains("struct crate::CompilationResult"));
    }

    #[test]
    fn network_round_trip_through_the_decision_interface() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let mut state = State::new();
        std::thread::spawn(move || {
            serve_on(listener, LAYER, TOKEN.to_vec(), "test".to_string(), move |op, r| handle(&mut state, op, r))
        });
        let request = obj(vec![("policy", Value::Str(POLICY.to_string()))]);
        let reply = call(&addr, LAYER, TOKEN, "compile", &request).expect("call");
        assert_eq!(reply.result, PolicyCompiler::new().compile(POLICY).to_wire());
        let forged = call(&addr, LAYER, b"wrong-token-wrong-token-wrong-token!", "compile", &request);
        assert!(forged.unwrap_err().contains("unauthenticated"));
    }
}

#[cfg(test)]
mod rules_tests {
    use super::{LAYER, OPS, RULES};
    use crate::agios_wire::{call, call_in, describe, serve_on_rules, Value};
    use std::net::TcpListener;

    const TOKEN: &[u8] = b"pilot-token-0123456789abcdefghijkl";

    #[test]
    fn the_protocol_applies_this_layers_rules() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        std::thread::spawn(move || {
            serve_on_rules(listener, LAYER, TOKEN.to_vec(), "epoch-a".to_string(), RULES, |op, _| match op {
                "describe" => Ok(describe(LAYER, OPS, Vec::new())),
                _ => Err(format!("unknown op `{}`", op)),
            })
        });
        let described = call(&addr, LAYER, TOKEN, "describe", &Value::Null).expect("describe").result;
        // Every decision op is one of the layer's ops, and describe lists it.
        for (op, _, _) in RULES.verdicts {
            assert!(OPS.iter().any(|(name, _, _)| name == op), "{} is not an op", op);
            assert!(described.get("verdicts").and_then(|v| v.get(op)).is_some(), "describe omits {}", op);
        }
        // The layer keeps state between calls: a request must name the epoch
        // it was made for, and one made for an earlier instance is refused.
        assert_eq!(described.get("epoch_bound"), Some(&Value::Bool(true)));
        let unnamed = call(&addr, LAYER, TOKEN, "no_such_op", &Value::Null).unwrap_err();
        assert!(unnamed.starts_with("epoch required"), "{}", unnamed);
        let stale = call_in(&addr, LAYER, TOKEN, "no_such_op", &Value::Null, "epoch-0").unwrap_err();
        assert!(stale.starts_with("layer restarted"), "{}", stale);
        let named = call_in(&addr, LAYER, TOKEN, "no_such_op", &Value::Null, "epoch-a").unwrap_err();
        assert!(named.contains("unknown op"), "{}", named);
    }
}
