//! Native core of the Agent SDK (`cello.agent`, preview in 1.5.0).
//!
//! Rust owns the provider HTTP calls, stream parsing, retries and tool-argument
//! validation; none of it holds the GIL. Python declares agents and tools and
//! runs the tool bodies (see `python/cello/agent/`).

pub mod provider;
pub mod validate;

use std::sync::Arc;
use std::time::Duration;

use pyo3::exceptions::{PyStopAsyncIteration, PyTypeError, PyValueError};
use pyo3::prelude::*;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::json::{json_to_python, python_to_json};
use provider::{Kind, Provider, ProviderError};

pyo3::create_exception!(
    _cello,
    AgentProviderError,
    pyo3::exceptions::PyRuntimeError,
    "An LLM provider call failed. args: (message, status or None, retryable)."
);

fn to_py_err(e: ProviderError) -> PyErr {
    AgentProviderError::new_err((e.message, e.status, e.retryable))
}

fn to_json(py: Python<'_>, obj: &PyAny) -> PyResult<Value> {
    python_to_json(py, obj).map_err(PyValueError::new_err)
}

/// A configured LLM provider. Holds the API key; its repr never shows it.
///
/// `kind` is `"anthropic"` or `"openai"` (OpenAI-compatible servers too, via
/// `base_url`).
#[pyclass(name = "AgentProvider", module = "cello._cello")]
pub struct PyAgentProvider {
    inner: Arc<Provider>,
}

#[pymethods]
impl PyAgentProvider {
    #[new]
    #[pyo3(signature = (kind, api_key, base_url=None, timeout=600.0, max_retries=2, headers=None))]
    fn new(
        kind: &str,
        api_key: String,
        base_url: Option<String>,
        timeout: f64,
        max_retries: u32,
        headers: Option<std::collections::HashMap<String, String>>,
    ) -> PyResult<Self> {
        let kind = Kind::parse(kind).ok_or_else(|| {
            PyValueError::new_err(format!(
                "unknown provider kind {kind:?}: use 'anthropic' or 'openai'"
            ))
        })?;
        let timeout = Duration::try_from_secs_f64(timeout)
            .ok()
            .filter(|d| !d.is_zero())
            .ok_or_else(|| PyValueError::new_err("timeout must be a positive number of seconds"))?;
        let headers = headers.unwrap_or_default().into_iter().collect();
        let inner = Provider::new(kind, api_key, base_url, timeout, max_retries, headers)
            .map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    #[getter]
    fn kind(&self) -> &'static str {
        self.inner.kind.name()
    }

    #[getter]
    fn base_url(&self) -> String {
        self.inner.base_url.clone()
    }

    fn __repr__(&self) -> String {
        format!(
            "AgentProvider(kind={:?}, base_url={:?})",
            self.inner.kind.name(),
            self.inner.base_url
        )
    }

    /// Send a neutral request and await the final message (a dict).
    fn complete<'py>(&self, py: Python<'py>, request: &PyAny) -> PyResult<&'py PyAny> {
        let request = to_json(py, request)?;
        let provider = self.inner.clone();
        crate::async_bridge::future_into_py_with(py, async move {
            let msg = provider.run(&request, None).await.map_err(to_py_err)?;
            Ok(move |py: Python<'_>| json_to_python(py, &msg))
        })
    }

    /// Send a neutral request and iterate its events with `async for`. The
    /// last event is `{"type": "message_end", "message": {...}}`.
    fn stream(&self, py: Python<'_>, request: &PyAny) -> PyResult<PyAgentStream> {
        let request = to_json(py, request)?;
        let provider = self.inner.clone();
        let (tx, rx) = mpsc::channel::<Value>(256);
        let (err_tx, err_rx) = tokio::sync::oneshot::channel::<ProviderError>();
        let handle = crate::async_bridge::spawn(async move {
            match provider.run(&request, Some(&tx)).await {
                Ok(msg) => {
                    let _ = tx
                        .send(serde_json::json!({"type": "message_end", "message": msg}))
                        .await;
                }
                Err(e) => {
                    let _ = err_tx.send(e);
                }
            }
        })?;
        Ok(PyAgentStream {
            rx: Arc::new(tokio::sync::Mutex::new(rx)),
            err: Arc::new(tokio::sync::Mutex::new(Some(err_rx))),
            abort: handle.abort_handle(),
        })
    }
}

/// Async iterator over a provider stream's events.
#[pyclass(name = "AgentStream", module = "cello._cello")]
pub struct PyAgentStream {
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Value>>>,
    err: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<ProviderError>>>>,
    abort: tokio::task::AbortHandle,
}

#[pymethods]
impl PyAgentStream {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Option<&'py PyAny>> {
        let rx = self.rx.clone();
        let err = self.err.clone();
        let fut = crate::async_bridge::future_into_py_with(py, async move {
            let next = rx.lock().await.recv().await;
            match next {
                Some(v) => Ok(move |py: Python<'_>| json_to_python(py, &v)),
                None => {
                    // The producer finished: an error, or the end of the stream.
                    let pending = err.lock().await.take();
                    if let Some(e) = pending {
                        if let Ok(e) = e.await {
                            return Err(to_py_err(e));
                        }
                    }
                    Err(PyStopAsyncIteration::new_err(()))
                }
            }
        })?;
        Ok(Some(fut))
    }

    /// Stop reading the provider stream (the HTTP request is dropped).
    fn close(&self) {
        self.abort.abort();
    }
}

impl Drop for PyAgentStream {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// A tool's input JSON Schema, validated natively.
#[pyclass(name = "ToolSchema", module = "cello._cello")]
pub struct PyToolSchema {
    // Patterns are compiled once here, not on every validation.
    validator: validate::Validator,
}

#[pymethods]
impl PyToolSchema {
    #[new]
    fn new(py: Python<'_>, schema: &PyAny) -> PyResult<Self> {
        let schema = to_json(py, schema)?;
        if !schema.is_object() {
            return Err(PyTypeError::new_err(
                "a tool schema must be a dict (JSON Schema object)",
            ));
        }
        Ok(Self {
            validator: validate::Validator::new(schema),
        })
    }

    /// Validate tool arguments. Returns a list of error strings (empty = valid).
    fn validate(&self, py: Python<'_>, value: &PyAny) -> PyResult<Vec<String>> {
        let value = to_json(py, value)?;
        Ok(py.allow_threads(|| self.validator.validate(&value)))
    }

    #[getter]
    fn schema(&self, py: Python<'_>) -> PyResult<PyObject> {
        json_to_python(py, self.validator.schema())
    }
}

/// Register the agent classes on the extension module.
pub fn register(py: Python<'_>, m: &PyModule) -> PyResult<()> {
    m.add_class::<PyAgentProvider>()?;
    m.add_class::<PyAgentStream>()?;
    m.add_class::<PyToolSchema>()?;
    m.add("AgentProviderError", py.get_type::<AgentProviderError>())?;
    Ok(())
}
