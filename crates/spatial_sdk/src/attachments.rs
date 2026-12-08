use std::collections::BTreeMap;

use anyhow::{ensure, Context};

use crate::protocol::{FacetColumn, Frame};
use crate::Result;

#[derive(Debug)]
enum Attachment {
    Owned(Vec<u8>),
    Frame(Frame),
}

#[derive(Debug, Default)]
pub struct AttachmentMap(BTreeMap<u32, Attachment>);

impl AttachmentMap {
    pub fn insert(&mut self, id: u32, bytes: Vec<u8>) {
        self.0.insert(id, Attachment::Owned(bytes));
    }

    pub(crate) fn insert_frame(&mut self, id: u32, frame: Frame) -> Result<()> {
        ensure!(!self.0.contains_key(&id), "duplicate attachment {id}");
        self.0.insert(id, Attachment::Frame(frame));
        Ok(())
    }

    pub fn get(&self, id: u32) -> Option<&[u8]> {
        match self.0.get(&id)? {
            Attachment::Owned(bytes) => Some(bytes),
            Attachment::Frame(frame) => frame.decode_attachment().ok().map(|(_, bytes)| bytes),
        }
    }

    pub(crate) fn remove(&mut self, id: u32) -> Option<Vec<u8>> {
        match self.0.remove(&id)? {
            Attachment::Owned(bytes) => Some(bytes),
            Attachment::Frame(mut frame) => {
                let (_, bytes) = frame.decode_attachment().ok()?;
                let offset = frame.payload.len() - bytes.len();
                frame.payload.drain(..offset);
                Some(frame.payload)
            }
        }
    }

    pub fn numeric(&self, column: &FacetColumn) -> Result<Vec<Option<f32>>> {
        let FacetColumn::NumericF32 {
            attachment_id, len, ..
        } = column
        else {
            anyhow::bail!("expected a numeric facet column");
        };
        let bytes = self
            .get(*attachment_id)
            .context("missing numeric attachment")?;
        check_len(bytes, *len)?;
        Ok(decode_f32_le(bytes)?
            .into_iter()
            .map(|value| (!value.is_nan()).then_some(value))
            .collect())
    }

    pub fn numeric_f64(&self, column: &FacetColumn) -> Result<Vec<Option<f64>>> {
        let FacetColumn::NumericF64 {
            attachment_id, len, ..
        } = column
        else {
            anyhow::bail!("expected a numeric_f64 facet column");
        };
        let bytes = self
            .get(*attachment_id)
            .context("missing numeric attachment")?;
        ensure!(
            len.checked_mul(8) == Some(bytes.len()),
            "attachment length differs from column length"
        );
        let (words, _) = bytes.as_chunks::<8>();
        Ok(words
            .iter()
            .map(|&word| {
                let value = f64::from_le_bytes(word);
                (!value.is_nan()).then_some(value)
            })
            .collect())
    }

    pub fn categorical<'a>(&self, column: &'a FacetColumn) -> Result<Vec<Option<&'a str>>> {
        let decoded;
        let (dict, codes, null_code) = match column {
            FacetColumn::Categorical {
                dict,
                codes_attachment_id,
                null_code,
                len,
                ..
            } => {
                let bytes = self
                    .get(*codes_attachment_id)
                    .context("missing categorical attachment")?;
                check_len(bytes, *len)?;
                decoded = decode_u32_le(bytes)?;
                (dict, decoded.as_slice(), *null_code)
            }
            FacetColumn::CategoricalInline {
                dict,
                codes,
                null_code,
                ..
            } => (dict, codes.as_slice(), *null_code),
            _ => anyhow::bail!("expected a categorical facet column"),
        };
        codes
            .iter()
            .map(|&code| {
                if code == null_code {
                    return Ok(None);
                }
                let value = dict
                    .get(code as usize)
                    .context("categorical code outside dictionary")?;
                Ok(Some(value.as_str()))
            })
            .collect()
    }
}

fn check_len(bytes: &[u8], len: usize) -> Result<()> {
    ensure!(
        len.checked_mul(4) == Some(bytes.len()),
        "attachment length differs from column length"
    );
    Ok(())
}

pub fn encode_f32_le(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

pub fn decode_f32_le(bytes: &[u8]) -> Result<Vec<f32>> {
    decode_words(bytes, f32::from_le_bytes)
}

pub fn encode_u32_le(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

pub fn decode_u32_le(bytes: &[u8]) -> Result<Vec<u32>> {
    decode_words(bytes, u32::from_le_bytes)
}

fn decode_words<T>(bytes: &[u8], decode: impl Fn([u8; 4]) -> T) -> Result<Vec<T>> {
    let (words, remainder) = bytes.as_chunks::<4>();
    ensure!(
        remainder.is_empty(),
        "expected an array of four-byte values"
    );
    Ok(words.iter().copied().map(decode).collect())
}
