//! IDM RMI value model and dispatcher.
//!
//! Mirrors `com.xiaomi.idm.api.proto.RMIBasicDataType`: every remote method
//! argument is one of six protobuf wrappers with a single `v` field (tag 1).
//! `IDMRMINative` marshals those wrappers for the remote method id; the Rust
//! side keeps the same encoding and adds a dispatcher so a local method can
//! answer over TCP/MPP/CoAP (`AppRpcChannel`).

use std::collections::HashMap;
use std::sync::Arc;

use prost::Message;

/// Protobuf `Boolean{v}`.
#[derive(Clone, PartialEq, Message)]
pub struct BooleanValue {
    #[prost(bool, tag = "1")]
    pub v: bool,
}

/// Protobuf `Double{v}`.
#[derive(Clone, PartialEq, Message)]
pub struct DoubleValue {
    #[prost(double, tag = "1")]
    pub v: f64,
}

/// Protobuf `Float{v}`.
#[derive(Clone, PartialEq, Message)]
pub struct FloatValue {
    #[prost(float, tag = "1")]
    pub v: f32,
}

/// Protobuf `Integer{v}`.
#[derive(Clone, PartialEq, Message)]
pub struct IntegerValue {
    #[prost(int32, tag = "1")]
    pub v: i32,
}

/// Protobuf `Long{v}`.
#[derive(Clone, PartialEq, Message)]
pub struct LongValue {
    #[prost(int64, tag = "1")]
    pub v: i64,
}

/// Protobuf `String{v}`.
#[derive(Clone, PartialEq, Message)]
pub struct StringValue {
    #[prost(string, tag = "1")]
    pub v: String,
}

/// One RMI argument.
#[derive(Debug, Clone, PartialEq)]
pub enum RmiValue {
    Boolean(bool),
    Double(f64),
    Float(f32),
    Integer(i32),
    Long(i64),
    String(String),
}

impl RmiValue {
    /// Declared `RmiKind` corresponding to this value variant.
    pub fn data_type(&self) -> RmiKind {
        match self {
            Self::Boolean(_) => RmiKind::Boolean,
            Self::Double(_) => RmiKind::Double,
            Self::Float(_) => RmiKind::Float,
            Self::Integer(_) => RmiKind::Integer,
            Self::Long(_) => RmiKind::Long,
            Self::String(_) => RmiKind::String,
        }
    }

    /// Encode as the matching `RMIBasicDataType` wrapper.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Boolean(v) => BooleanValue { v: *v }.encode_to_vec(),
            Self::Double(v) => DoubleValue { v: *v }.encode_to_vec(),
            Self::Float(v) => FloatValue { v: *v }.encode_to_vec(),
            Self::Integer(v) => IntegerValue { v: *v }.encode_to_vec(),
            Self::Long(v) => LongValue { v: *v }.encode_to_vec(),
            Self::String(v) => StringValue { v: v.clone() }.encode_to_vec(),
        }
    }

    /// Decode using the declared parameter kind.
    pub fn decode(kind: RmiKind, bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(match kind {
            RmiKind::Boolean => Self::Boolean(BooleanValue::decode(bytes)?.v),
            RmiKind::Double => Self::Double(DoubleValue::decode(bytes)?.v),
            RmiKind::Float => Self::Float(FloatValue::decode(bytes)?.v),
            RmiKind::Integer => Self::Integer(IntegerValue::decode(bytes)?.v),
            RmiKind::Long => Self::Long(LongValue::decode(bytes)?.v),
            RmiKind::String => Self::String(StringValue::decode(bytes)?.v),
        })
    }
}

/// Declared wrapper kind for one parameter/return slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RmiKind {
    Boolean,
    Double,
    Float,
    Integer,
    Long,
    String,
}

/// Remote method signature used to decode arguments and encode results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RmiMethodSpec {
    pub method_id: i32,
    pub params: Vec<RmiKind>,
    pub result: RmiKind,
}

/// RMI handler returns the encoded result value.
pub type RmiHandler = Arc<dyn Fn(&[RmiValue]) -> anyhow::Result<RmiValue> + Send + Sync>;

/// Method-id keyed dispatcher.
#[derive(Default)]
pub struct RmiDispatcher {
    methods: HashMap<i32, (RmiMethodSpec, RmiHandler)>,
}

impl RmiDispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, spec: RmiMethodSpec, handler: RmiHandler) {
        self.methods.insert(spec.method_id, (spec, handler));
    }

    pub fn method(&self, method_id: i32) -> Option<&RmiMethodSpec> {
        self.methods.get(&method_id).map(|(spec, _)| spec)
    }

    pub fn method_ids(&self) -> Vec<i32> {
        let mut ids: Vec<i32> = self.methods.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Decode one call (`method_id || for each param: len || bytes`) and run it.
    pub fn call(&self, method_id: i32, args: &[Vec<u8>]) -> anyhow::Result<RmiValue> {
        let (spec, handler) = self
            .methods
            .get(&method_id)
            .ok_or_else(|| anyhow::anyhow!("unknown RMI method {method_id}"))?;
        if args.len() != spec.params.len() {
            anyhow::bail!(
                "RMI method {method_id} expects {} args, got {}",
                spec.params.len(),
                args.len()
            );
        }
        let values = args
            .iter()
            .zip(&spec.params)
            .map(|(bytes, kind)| RmiValue::decode(*kind, bytes))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let return_val = handler(&values)?;
        if return_val.data_type() != spec.result {
            anyhow::bail!(
                "RMI method {method_id} return type mismatch: expected {:?}, got {:?}",
                spec.result,
                return_val.data_type()
            );
        }
        Ok(return_val)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrappers_roundtrip_through_declared_kinds() {
        let values = [
            (RmiKind::Boolean, RmiValue::Boolean(true)),
            (RmiKind::Double, RmiValue::Double(1.5)),
            (RmiKind::Float, RmiValue::Float(2.25)),
            (RmiKind::Integer, RmiValue::Integer(-7)),
            (RmiKind::Long, RmiValue::Long(9_000_000_000)),
            (RmiKind::String, RmiValue::String("hi".into())),
        ];
        for (kind, value) in values {
            let bytes = value.encode();
            assert_eq!(RmiValue::decode(kind, &bytes).unwrap(), value);
        }
    }

    #[test]
    fn dispatcher_calls_registered_method_and_rejects_bad_arity() {
        let mut dispatcher = RmiDispatcher::new();
        dispatcher.register(
            RmiMethodSpec {
                method_id: 7,
                params: vec![RmiKind::String, RmiKind::Integer],
                result: RmiKind::String,
            },
            Arc::new(|args| {
                let RmiValue::String(text) = &args[0] else {
                    anyhow::bail!("bad arg");
                };
                let RmiValue::Integer(times) = &args[1] else {
                    anyhow::bail!("bad arg");
                };
                Ok(RmiValue::String(text.repeat(*times as usize)))
            }),
        );
        assert_eq!(dispatcher.method_ids(), [7]);
        let result = dispatcher
            .call(
                7,
                &[
                    RmiValue::String("ab".into()).encode(),
                    RmiValue::Integer(3).encode(),
                ],
            )
            .unwrap();
        assert_eq!(result, RmiValue::String("ababab".into()));
        assert!(dispatcher.call(7, &[]).is_err());
        assert!(dispatcher.call(99, &[]).is_err());

        // Handler returning wrong RmiKind is rejected.
        dispatcher.register(
            RmiMethodSpec {
                method_id: 8,
                params: vec![],
                result: RmiKind::Integer,
            },
            Arc::new(|_| Ok(RmiValue::Boolean(true))),
        );
        assert!(dispatcher.call(8, &[]).is_err());
    }
}
