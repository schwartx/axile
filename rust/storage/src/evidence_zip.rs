//! Write each already-redacted member directly to the temporary evidence archive.

use std::fs::File;
use std::io::Write;

use pyo3::{exceptions::PyOSError, prelude::*, types::PyBytes};
use sha2::{Digest, Sha256};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

#[pyclass]
pub(crate) struct EvidenceZip {
    archive: Option<ZipWriter<File>>,
}

fn io_error(error: impl std::fmt::Display) -> PyErr {
    PyOSError::new_err(error.to_string())
}

#[pymethods]
impl EvidenceZip {
    #[new]
    fn new(py: Python<'_>, path: &str) -> PyResult<Self> {
        let file = py.detach(|| File::create(path)).map_err(io_error)?;
        Ok(Self {
            archive: Some(ZipWriter::new(file)),
        })
    }

    fn member(
        &mut self,
        py: Python<'_>,
        path: &str,
        chunks: &Bound<'_, PyAny>,
    ) -> PyResult<(usize, String)> {
        let archive = self
            .archive
            .as_mut()
            .ok_or_else(|| io_error("evidence archive already closed"))?;
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(6))
            .unix_permissions(0o600);
        py.detach(|| archive.start_file(path, options))
            .map_err(io_error)?;
        let mut checksum = Sha256::new();
        let mut size = 0;
        for chunk in chunks.try_iter()? {
            let chunk = chunk?;
            let data = chunk.cast::<PyBytes>()?.as_bytes();
            py.detach(|| {
                archive.write_all(data)?;
                checksum.update(data);
                Ok::<_, std::io::Error>(())
            })
            .map_err(io_error)?;
            size += data.len();
        }
        Ok((size, format!("{:x}", checksum.finalize())))
    }

    fn finish(&mut self, py: Python<'_>) -> PyResult<()> {
        let archive = self
            .archive
            .take()
            .ok_or_else(|| io_error("evidence archive already closed"))?;
        py.detach(|| archive.finish().map(drop)).map_err(io_error)
    }
}
