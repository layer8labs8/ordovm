//! Pure-Rust zero-dependency HTTPS client using Windows `winhttp.dll` dynamic FFI
//! (no `curl`, no OpenSSL, no `windows-sys`, no `dlltool.exe`).
//!
//! [`fetch`] supports request headers, manual redirect handling (so credentials are never
//! forwarded to a CDN) and streaming the body into any `Write` sink.

use crate::ImageError;
use std::io::Write;

/// An HTTP GET request.
#[derive(Debug, Clone)]
pub struct HttpRequest<'a> {
    pub url: &'a str,
    pub headers: Vec<(String, String)>,
    /// Follow 3xx redirects automatically. Disable to inspect `Location` yourself.
    pub follow_redirects: bool,
}

impl<'a> HttpRequest<'a> {
    pub fn get(url: &'a str) -> Self {
        Self {
            url,
            headers: Vec::new(),
            follow_redirects: true,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    pub fn no_redirects(mut self) -> Self {
        self.follow_redirects = false;
        self
    }
}

/// Response metadata. A 2xx body is streamed into the caller's sink; other bodies are
/// captured (first 4 KiB) in `error_body`.
#[derive(Debug, Clone, Default)]
pub struct HttpResponse {
    pub status: u32,
    pub location: Option<String>,
    pub content_type: Option<String>,
    pub body_bytes: u64,
    pub error_body: String,
}

impl HttpResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn is_redirect(&self) -> bool {
        (300..400).contains(&self.status) && self.location.is_some()
    }
}

#[cfg(windows)]
mod winhttp_impl {
    use super::{HttpRequest, HttpResponse, ImageError};
    use std::ffi::{CStr, c_void};
    use std::io::Write;

    type HINTERNET = *mut c_void;
    type BOOL = i32;

    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_QUERY_CONTENT_TYPE: u32 = 1;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_LOCATION: u32 = 33;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
    const WINHTTP_OPTION_REDIRECT_POLICY_NEVER: u32 = 0;
    const WINHTTP_OPTION_CLIENT_CERT_CONTEXT: u32 = 47;
    const ERROR_BODY_LIMIT: usize = 4096;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(name: *const u8) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
        fn GetLastError() -> u32;
    }

    type FnWinHttpOpen =
        unsafe extern "system" fn(*const u16, u32, *const u16, *const u16, u32) -> HINTERNET;
    type FnWinHttpConnect =
        unsafe extern "system" fn(HINTERNET, *const u16, u16, u32) -> HINTERNET;
    type FnWinHttpOpenRequest = unsafe extern "system" fn(
        HINTERNET,
        *const u16,
        *const u16,
        *const u16,
        *const u16,
        *const *const u16,
        u32,
    ) -> HINTERNET;
    type FnWinHttpSendRequest =
        unsafe extern "system" fn(HINTERNET, *const u16, u32, *const c_void, u32, u32, usize) -> BOOL;
    type FnWinHttpReceiveResponse = unsafe extern "system" fn(HINTERNET, *mut c_void) -> BOOL;
    type FnWinHttpQueryHeaders = unsafe extern "system" fn(
        HINTERNET,
        u32,
        *const u16,
        *mut c_void,
        *mut u32,
        *mut u32,
    ) -> BOOL;
    type FnWinHttpReadData =
        unsafe extern "system" fn(HINTERNET, *mut c_void, u32, *mut u32) -> BOOL;
    type FnWinHttpCloseHandle = unsafe extern "system" fn(HINTERNET) -> BOOL;
    type FnWinHttpSetOption = unsafe extern "system" fn(HINTERNET, u32, *const c_void, u32) -> BOOL;
    type FnWinHttpSetTimeouts = unsafe extern "system" fn(HINTERNET, i32, i32, i32, i32) -> BOOL;

    unsafe fn sym<T>(m: *mut c_void, name: &CStr) -> Result<T, ImageError> {
        let p = unsafe { GetProcAddress(m, name.as_ptr().cast()) };
        if p.is_null() {
            return Err(ImageError::Http(format!(
                "winhttp.dll missing symbol {}",
                name.to_string_lossy()
            )));
        }
        Ok(unsafe { std::mem::transmute_copy(&p) })
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct HandleGuard {
        h: HINTERNET,
        close: FnWinHttpCloseHandle,
    }
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.h.is_null() {
                unsafe {
                    (self.close)(self.h);
                }
            }
        }
    }

    /// Read a string response header, or `None` if absent.
    unsafe fn query_string(q: FnWinHttpQueryHeaders, req: HINTERNET, what: u32) -> Option<String> {
        let mut buf = vec![0u16; 4096];
        let mut len = (buf.len() * 2) as u32;
        let ok = unsafe {
            q(req, what, std::ptr::null(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut())
        };
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..(len as usize / 2)]))
    }

    pub fn fetch(req_spec: &HttpRequest<'_>, sink: &mut dyn Write) -> Result<HttpResponse, ImageError> {
        let url = req_spec.url;
        let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(ImageError::Http(format!("unsupported URL scheme: {url}")));
        };

        let (host_port, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) => (
                h,
                p.parse::<u16>()
                    .map_err(|_| ImageError::Http(format!("invalid port in {url}")))?,
            ),
            None => (host_port, if secure { 443 } else { 80 }),
        };

        unsafe {
            let dll = LoadLibraryA(c"winhttp.dll".as_ptr().cast());
            if dll.is_null() {
                return Err(ImageError::Http("cannot load winhttp.dll".into()));
            }
            let open: FnWinHttpOpen = sym(dll, c"WinHttpOpen")?;
            let connect: FnWinHttpConnect = sym(dll, c"WinHttpConnect")?;
            let open_req: FnWinHttpOpenRequest = sym(dll, c"WinHttpOpenRequest")?;
            let send_req: FnWinHttpSendRequest = sym(dll, c"WinHttpSendRequest")?;
            let recv_resp: FnWinHttpReceiveResponse = sym(dll, c"WinHttpReceiveResponse")?;
            let query_hdrs: FnWinHttpQueryHeaders = sym(dll, c"WinHttpQueryHeaders")?;
            let read_data: FnWinHttpReadData = sym(dll, c"WinHttpReadData")?;
            let close: FnWinHttpCloseHandle = sym(dll, c"WinHttpCloseHandle")?;
            let set_option: FnWinHttpSetOption = sym(dll, c"WinHttpSetOption")?;
            let set_timeouts: FnWinHttpSetTimeouts = sym(dll, c"WinHttpSetTimeouts")?;

            let ua = to_wide("OrdoVM/0.1");
            let session = open(
                ua.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            );
            if session.is_null() {
                return Err(ImageError::Http(format!(
                    "WinHttpOpen failed (err={})",
                    GetLastError()
                )));
            }
            let _session_g = HandleGuard { h: session, close };

            let host_w = to_wide(host);
            let conn = connect(session, host_w.as_ptr(), port, 0);
            if conn.is_null() {
                return Err(ImageError::Http(format!(
                    "WinHttpConnect({host}:{port}) failed (err={})",
                    GetLastError()
                )));
            }
            let _conn_g = HandleGuard { h: conn, close };

            let method_w = to_wide("GET");
            let path_w = to_wide(path);
            let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
            let req = open_req(
                conn,
                method_w.as_ptr(),
                path_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                flags,
            );
            if req.is_null() {
                return Err(ImageError::Http(format!(
                    "WinHttpOpenRequest failed (err={})",
                    GetLastError()
                )));
            }
            let _req_g = HandleGuard { h: req, close };

            // Resolve / connect / send / receive timeouts (ms); large layers stream slowly.
            let _ = set_timeouts(req, 30_000, 30_000, 60_000, 300_000);
            // Some servers, such as that of Fedora, would like to know who we are; without an answer
            // that there is no certificate, Windows gives up.
            let _ = set_option(req, WINHTTP_OPTION_CLIENT_CERT_CONTEXT, std::ptr::null(), 0);
            if !req_spec.follow_redirects {
                let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
                let _ = set_option(
                    req,
                    WINHTTP_OPTION_REDIRECT_POLICY,
                    (&policy as *const u32).cast(),
                    4,
                );
            }

            let headers: String = req_spec
                .headers
                .iter()
                .map(|(k, v)| format!("{k}: {v}\r\n"))
                .collect();
            let headers_w = to_wide(&headers);
            let (hdr_ptr, hdr_len) = if headers.is_empty() {
                (std::ptr::null(), 0)
            } else {
                // u32::MAX = NUL-terminated header string.
                (headers_w.as_ptr(), u32::MAX)
            };
            if send_req(req, hdr_ptr, hdr_len, std::ptr::null(), 0, 0, 0) == 0 {
                return Err(ImageError::Http(format!(
                    "WinHttpSendRequest failed (err={})",
                    GetLastError()
                )));
            }
            if recv_resp(req, std::ptr::null_mut()) == 0 {
                return Err(ImageError::Http(format!(
                    "WinHttpReceiveResponse failed (err={})",
                    GetLastError()
                )));
            }

            let mut resp = HttpResponse::default();
            let mut status_len: u32 = 4;
            let _ = query_hdrs(
                req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                std::ptr::null(),
                (&mut resp.status as *mut u32).cast(),
                &mut status_len,
                std::ptr::null_mut(),
            );
            resp.location = query_string(query_hdrs, req, WINHTTP_QUERY_LOCATION);
            resp.content_type = query_string(query_hdrs, req, WINHTTP_QUERY_CONTENT_TYPE);
            let success = resp.is_success();

            let mut chunk = vec![0u8; 256 * 1024];
            let mut err_body = Vec::new();
            loop {
                let mut bytes_read: u32 = 0;
                if read_data(
                    req,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut bytes_read,
                ) == 0
                {
                    return Err(ImageError::Http(format!(
                        "WinHttpReadData failed after {} bytes (err={})",
                        resp.body_bytes,
                        GetLastError()
                    )));
                }
                if bytes_read == 0 {
                    break;
                }
                let data = &chunk[..bytes_read as usize];
                if success {
                    sink.write_all(data)?;
                } else if err_body.len() < ERROR_BODY_LIMIT {
                    err_body.extend_from_slice(data);
                }
                resp.body_bytes += data.len() as u64;
            }
            resp.error_body = String::from_utf8_lossy(&err_body).into_owned();
            Ok(resp)
        }
    }
}

/// Perform a GET request, streaming a 2xx body into `sink`.
pub fn fetch(req: &HttpRequest<'_>, sink: &mut dyn Write) -> Result<HttpResponse, ImageError> {
    #[cfg(windows)]
    {
        winhttp_impl::fetch(req, sink)
    }
    #[cfg(not(windows))]
    {
        let _ = sink;
        Err(ImageError::Http(format!(
            "HTTP client not yet implemented on non-Windows hosts for {}",
            req.url
        )))
    }
}

/// Download an HTTP/HTTPS URL into memory using pure Rust + OS native TLS.
pub fn download_bytes(url: &str) -> Result<Vec<u8>, ImageError> {
    let mut out = Vec::new();
    let resp = fetch(&HttpRequest::get(url), &mut out)?;
    if resp.status != 200 {
        return Err(ImageError::Http(format!(
            "HTTP {} downloading {url}",
            resp.status
        )));
    }
    Ok(out)
}
