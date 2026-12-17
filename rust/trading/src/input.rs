//! 直接按现有 Serde 契约读取 Python 容器，保留缺省值、必填字段与合约规则校验。
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
use serde::de::{
    value::{Error, MapDeserializer, SeqDeserializer},
    Deserializer, Error as _, IntoDeserializer, Visitor,
};

pub(super) struct Input<'py>(pub Bound<'py, PyAny>);

impl<'de> IntoDeserializer<'de, Error> for Input<'_> {
    type Deserializer = Self;
    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de> Deserializer<'de> for Input<'_> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let obj = self.0;
        if let Ok(s) = obj.cast::<PyString>() {
            visitor.visit_str(&s.to_cow().map_err(Error::custom)?)
        } else if let Ok(f) = obj.cast::<PyFloat>() {
            let value = f.value();
            if !value.is_finite() {
                return Err(Error::custom("数值必须有限"));
            }
            visitor.visit_f64(value)
        } else if let Ok(b) = obj.cast::<PyBool>() {
            visitor.visit_bool(b.is_true())
        } else if obj.is_instance_of::<PyInt>() {
            visitor.visit_i64(obj.extract().map_err(Error::custom)?)
        } else if let Ok(d) = obj.cast::<PyDict>() {
            MapDeserializer::new(d.iter().map(|(k, v)| (Input(k), Input(v))))
                .deserialize_any(visitor)
        } else if let Ok(list) = obj.cast::<PyList>() {
            SeqDeserializer::new(list.iter().map(Input)).deserialize_any(visitor)
        } else if let Ok(tuple) = obj.cast::<PyTuple>() {
            SeqDeserializer::new(tuple.iter().map(Input)).deserialize_any(visitor)
        } else if obj.is_none() {
            visitor.visit_unit()
        } else {
            Err(Error::custom("合约输入仅支持字典、序列和基础类型"))
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.0.is_none() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf
        unit unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier ignored_any
    }
}
