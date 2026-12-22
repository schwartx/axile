//! HTTP query fields retain their wire names. Reject invalid filters before reading data.
use axum::{
    extract::{rejection::JsonRejection, FromRequest, FromRequestParts, Request},
    http::request::Parts,
    Json,
};
use serde::{
    de::{value::MapAccessDeserializer, DeserializeOwned, MapAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::json;
use std::collections::HashMap;

use super::{Error, Result};

pub(super) fn decimal_id(value: &str) -> Option<i64> {
    if value.bytes().all(|b| b.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

pub(super) struct Params(HashMap<String, String>);

impl<S: Send + Sync> FromRequestParts<S> for Params {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self> {
        Ok(Self(
            form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
                .into_owned()
                .collect(),
        ))
    }
}

impl Params {
    fn invalid(field: &str, reason: &str) -> Error {
        Error::invalid(
            json!([{"type":"value_error","loc":["query",field],"msg":reason,"input":null}]),
        )
    }

    pub fn only(&self, allowed: &[&str]) -> Result<()> {
        if let Some(field) = self.0.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(Self::invalid(field, "不支持的查询参数"));
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn required(&self, key: &str) -> Result<&str> {
        self.get(key)
            .ok_or_else(|| Self::invalid(key, "缺少必填参数"))
    }

    pub fn int(&self, key: &str, default: i64, min: i64, max: i64) -> Result<i64> {
        Ok(self.optional_int(key, min, max)?.unwrap_or(default))
    }

    pub fn optional_int(&self, key: &str, min: i64, max: i64) -> Result<Option<i64>> {
        self.get(key)
            .map(|raw| {
                raw.parse()
                    .ok()
                    .filter(|v| (min..=max).contains(v))
                    .ok_or_else(|| Self::invalid(key, &format!("请输入 {min} 到 {max} 之间的整数")))
            })
            .transpose()
    }

    pub fn boolean(&self, key: &str, default: bool) -> Result<bool> {
        let Some(value) = self.get(key) else {
            return Ok(default);
        };
        match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "y" | "t" | "yes" => Ok(true),
            "0" | "false" | "off" | "n" | "f" | "no" => Ok(false),
            _ => Err(Self::invalid(key, "需要布尔值")),
        }
    }

    pub fn page(&self) -> Result<(i64, i64)> {
        Ok((
            self.int("skip", 0, 0, i64::MAX)?,
            self.int("limit", 100, 1, 500)?,
        ))
    }
}

// 表单必须是 JSON 对象。Serde 默认也允许按字段顺序把数组反序列化为结构体。
#[derive(serde::Serialize)]
pub(super) struct Input<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Input<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
            type Value = Input<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Input)
            }
        }
        deserializer.deserialize_map(Object(std::marker::PhantomData))
    }
}

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Input<T> {
    type Rejection = JsonRejection;
    async fn from_request(
        request: Request,
        state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        Json::from_request(request, state)
            .await
            .map(|Json(value)| value)
    }
}
