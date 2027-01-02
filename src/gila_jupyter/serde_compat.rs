#![allow(unused_imports)]
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::cli::*;
use super::notebook::*;
use super::process::*;
use super::registry::*;
use super::server::*;
#[cfg(windows)]
use super::windows::*;


pub(crate) mod instance_id_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(data: &[u8; 16], ser: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut encoded = String::with_capacity(32);
        for byte in data {
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        ser.serialize_str(&encoded)
    }

    pub fn deserialize<'de, D>(de: D) -> Result<[u8; 16], D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(de)?;
        if s.len() != 32
            || !s
                .as_bytes()
                .iter()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
        {
            return Err(serde::de::Error::custom(
                "instance_id must be exactly 32 lowercase hex characters",
            ));
        }

        fn nibble(byte: u8) -> u8 {
            match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => unreachable!("validated lowercase hex above"),
            }
        }

        let mut bytes = [0u8; 16];
        let (pairs, remainder) = s.as_bytes().as_chunks::<2>();
        debug_assert!(remainder.is_empty());
        for (index, pair) in pairs.iter().enumerate() {
            bytes[index] = (nibble(pair[0]) << 4) | nibble(pair[1]);
        }
        Ok(bytes)
    }
}

pub(crate) fn deserialize_server_map<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<u64, ServerRecord>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct UniqueServerMapVisitor;

    impl<'de> serde::de::Visitor<'de> for UniqueServerMapVisitor {
        type Value = BTreeMap<u64, ServerRecord>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a server map with unique numeric handle keys")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut servers = BTreeMap::new();
            while let Some((handle, record)) = map.next_entry::<u64, ServerRecord>()? {
                if servers.insert(handle, record).is_some() {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate server handle key: {handle}"
                    )));
                }
            }
            Ok(servers)
        }
    }

    deserializer.deserialize_map(UniqueServerMapVisitor)
}

pub(crate) fn deserialize_string_server_map<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, ServerRecord>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct UniqueStringServerMapVisitor;

    impl<'de> serde::de::Visitor<'de> for UniqueStringServerMapVisitor {
        type Value = BTreeMap<String, ServerRecord>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a server map with unique string handle keys")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut servers = BTreeMap::new();
            while let Some((handle, record)) = map.next_entry::<String, ServerRecord>()? {
                if servers.insert(handle.clone(), record).is_some() {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate server handle key: {handle}"
                    )));
                }
            }
            Ok(servers)
        }
    }

    deserializer.deserialize_map(UniqueStringServerMapVisitor)
}
