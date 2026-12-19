//! Rust-native async HTTP client exposed to Python via PyO3.
//!
//! Backed by reqwest + Tokio. The GIL is never held during network I/O —
//! requests run on the `cello-io` thread via `crate::async_bridge`, so HTTP
//! wait time is pure Rust with no Python scheduler overhead.

use std::collections::HashMap;

use pyo3::prelude::*;
use pyo3::types::PyBytes;

// ── Response ──────────────────────────────────────────────────────────────────

/// HTTP response returned by `AsyncClient`.
#[pyclass(name = "HttpResponse")]
pub struct PyHttpResponse {
    #[pyo3(get)]
    pub status: u16,
    body: Vec<u8>,
    /// Every response header in order (names lowercase); repeats kept.
    hdrs: Vec<(String, String)>,
}

#[pymethods]
impl PyHttpResponse {
    /// Raw response body as bytes.
    #[getter]
    fn content<'py>(&self, py: Python<'py>) -> &'py PyBytes {
        PyBytes::new(py, &self.body)
    }

    /// Response body decoded as UTF-8 text.
    #[getter]
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// Response headers as a plain dict (lowercase names). A repeated header
    /// is joined with `", "` (as `requests` does) instead of keeping only
    /// the last one; use `get_all()` for the separate values (`Set-Cookie`).
    #[getter]
    fn headers(&self) -> HashMap<String, String> {
        join_headers(&self.hdrs)
    }

    /// Every value of header `name` (case-insensitive), in order.
    fn get_all(&self, name: &str) -> Vec<String> {
        self.hdrs
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
            .collect()
    }

    /// Parse response body as JSON, returning a Python object.
    fn json(&self, py: Python<'_>) -> PyResult<PyObject> {
        let json_mod = py.import("json")?;
        let raw = PyBytes::new(py, &self.body);
        Ok(json_mod.call_method1("loads", (raw,))?.into_py(py))
    }

    fn __repr__(&self) -> String {
        format!("<HttpResponse status={}>", self.status)
    }
}

// ── Client ────────────────────────────────────────────────────────────────────

/// Rust-native async HTTP client.
///
/// Backed by `reqwest` + Tokio. The GIL is released for the entire duration
/// of the network I/O — no thread-pool, no asyncio scheduler overhead.
///
/// Example::
///
///     from cello import App, AsyncClient
///
///     client = AsyncClient()
///
///     @app.get("/proxy")
///     async def proxy(request):
///         resp = await client.get("https://example.com")
///         return {"status": resp.status, "body": resp.text}
#[pyclass(name = "AsyncClient")]
pub struct PyAsyncClient {
    client: reqwest::Client,
}

#[pymethods]
impl PyAsyncClient {
    #[new]
    #[pyo3(signature = (timeout = 30.0))]
    fn new(timeout: f64) -> PyResult<Self> {
        let timeout = std::time::Duration::try_from_secs_f64(timeout)
            .ok()
            .filter(|d| !d.is_zero())
            .ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err(
                    "timeout must be a positive number of seconds",
                )
            })?;
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
        Ok(Self { client })
    }

    /// Send a GET request.
    #[pyo3(signature = (url, headers = None))]
    fn get<'py>(
        &self,
        py: Python<'py>,
        url: String,
        headers: Option<HashMap<String, String>>,
    ) -> PyResult<&'py PyAny> {
        let client = self.client.clone();
        crate::async_bridge::future_into_py(py, async move {
            dispatch(client.get(&url), headers, None, None).await
        })
    }

    /// Send a POST request.
    #[pyo3(signature = (url, json = None, content = None, headers = None))]
    fn post<'py>(
        &self,
        py: Python<'py>,
        url: String,
        json: Option<PyObject>,
        content: Option<Vec<u8>>,
        headers: Option<HashMap<String, String>>,
    ) -> PyResult<&'py PyAny> {
        let json_bytes = to_json_bytes(py, json)?;
        let client = self.client.clone();
        crate::async_bridge::future_into_py(py, async move {
            dispatch(client.post(&url), headers, json_bytes, content).await
        })
    }

    /// Send a PUT request.
    #[pyo3(signature = (url, json = None, content = None, headers = None))]
    fn put<'py>(
        &self,
        py: Python<'py>,
        url: String,
        json: Option<PyObject>,
        content: Option<Vec<u8>>,
        headers: Option<HashMap<String, String>>,
    ) -> PyResult<&'py PyAny> {
        let json_bytes = to_json_bytes(py, json)?;
        let client = self.client.clone();
        crate::async_bridge::future_into_py(py, async move {
            dispatch(client.put(&url), headers, json_bytes, content).await
        })
    }

    /// Send a PATCH request.
    #[pyo3(signature = (url, json = None, content = None, headers = None))]
    fn patch<'py>(
        &self,
        py: Python<'py>,
        url: String,
        json: Option<PyObject>,
        content: Option<Vec<u8>>,
        headers: Option<HashMap<String, String>>,
    ) -> PyResult<&'py PyAny> {
        let json_bytes = to_json_bytes(py, json)?;
        let client = self.client.clone();
        crate::async_bridge::future_into_py(py, async move {
            dispatch(client.patch(&url), headers, json_bytes, content).await
        })
    }

    /// Send a DELETE request.
    #[pyo3(signature = (url, headers = None))]
    fn delete<'py>(
        &self,
        py: Python<'py>,
        url: String,
        headers: Option<HashMap<String, String>>,
    ) -> PyResult<&'py PyAny> {
        let client = self.client.clone();
        crate::async_bridge::future_into_py(py, async move {
            dispatch(client.delete(&url), headers, None, None).await
        })
    }

    /// Async context manager support — `async with AsyncClient() as client`.
    fn __aenter__<'py>(slf: PyRef<'py, Self>, py: Python<'py>) -> PyResult<&'py PyAny> {
        let py_self = slf.into_py(py);
        crate::async_bridge::ready(py, py_self)
    }

    fn __aexit__<'py>(
        &self,
        py: Python<'py>,
        _exc_type: PyObject,
        _exc_val: PyObject,
        _exc_tb: PyObject,
    ) -> PyResult<&'py PyAny> {
        crate::async_bridge::ready(py, py.None())
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Serialize a Python object to JSON bytes while the GIL is held.
/// Returns `None` when `json` is `None` (no body).
fn to_json_bytes(py: Python<'_>, json: Option<PyObject>) -> PyResult<Option<Vec<u8>>> {
    match json {
        None => Ok(None),
        Some(obj) => {
            let s = py
                .import("json")?
                .call_method1("dumps", (obj.as_ref(py),))?
                .extract::<String>()?;
            Ok(Some(s.into_bytes()))
        }
    }
}

/// Build and fire the request, then collect the response into a `PyHttpResponse`.
///
/// Runs entirely without the GIL; the response object is created on the
/// event-loop thread when the awaitable resolves.
async fn dispatch(
    mut builder: reqwest::RequestBuilder,
    headers: Option<HashMap<String, String>>,
    json_bytes: Option<Vec<u8>>,
    content: Option<Vec<u8>>,
) -> PyResult<PyHttpResponse> {
    if let Some(hdrs) = headers {
        for (k, v) in hdrs {
            builder = builder.header(k.as_str(), v.as_str());
        }
    }

    if let Some(bytes) = json_bytes {
        builder = builder
            .header("Content-Type", "application/json")
            .body(bytes);
    } else if let Some(body) = content {
        builder = builder.body(body);
    }

    let resp = builder
        .send()
        .await
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;

    let status = resp.status().as_u16();
    let hdrs: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.to_string(), v.to_string())))
        .collect();
    let body = resp
        .bytes()
        .await
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?
        .to_vec();

    Ok(PyHttpResponse { status, body, hdrs })
}

/// Headers as a dict, repeated names joined with `", "`.
fn join_headers(hdrs: &[(String, String)]) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::with_capacity(hdrs.len());
    for (k, v) in hdrs {
        match out.get_mut(k) {
            Some(existing) => {
                existing.push_str(", ");
                existing.push_str(v);
            }
            None => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod join_tests {
    use super::*;

    #[test]
    fn repeated_headers_are_kept() {
        let h = vec![
            ("set-cookie".to_string(), "a=1".to_string()),
            ("content-type".to_string(), "text/plain".to_string()),
            ("set-cookie".to_string(), "b=2".to_string()),
        ];
        let d = join_headers(&h);
        assert_eq!(d["set-cookie"], "a=1, b=2");
        assert_eq!(d["content-type"], "text/plain");
    }
}
