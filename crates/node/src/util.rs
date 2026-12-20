//! Utilities for configuration and build.

#[cfg(feature = "node")]
use crate::error::Error;

/// build_version of program
pub fn build_version() -> String {
    let mut infos = vec![];
    if let Some(version) = option_env!("CARGO_PKG_VERSION") {
        infos.push(version);
    };
    if let Some(git_hash) = option_env!("GIT_SHORT_HASH") {
        infos.push(git_hash);
    }
    infos.join("-")
}

/// Expand path with "~" to absolute path.
#[cfg(feature = "node")]
pub fn expand_home<P>(path: P) -> Result<std::path::PathBuf, Error>
where P: AsRef<std::path::Path> {
    let Ok(stripped) = path.as_ref().strip_prefix("~") else {
        return Ok(path.as_ref().to_path_buf());
    };

    let Some(mut p) = home::home_dir() else {
        return Err(Error::HomeDirError);
    };

    p.push(stripped);

    Ok(p)
}

/// Create parent directory of a path if not exists.
#[cfg(feature = "node")]
pub fn ensure_parent_dir<P>(path: P) -> Result<(), Error>
where P: AsRef<std::path::Path> {
    let path = expand_home(path)?;
    let parent = path.parent().ok_or(Error::ParentDirError)?;
    if !parent.is_dir() {
        std::fs::create_dir_all(parent).map_err(|e| Error::CreateFileError(e.to_string()))?;
    };
    Ok(())
}

#[cfg(feature = "node")]
pub mod loader {
    //! A module to help user load config from local file or remote url.

    use std::io::Read;
    use std::time::Duration;

    use async_trait::async_trait;
    use reqwest::Url;
    use serde::de::DeserializeOwned;

    use crate::seed::Seed;

    /// Maximum payload size in bytes accepted when loading a local or remote resource.
    const MAX_RESOURCE_BYTES: usize = 4 * 1_024 * 1_024;
    /// Request timeout for fetching a remote resource over HTTP(S).
    const RESOURCE_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

    /// Typed failures raised by [`ResourceLoader::load`].
    #[derive(Debug, thiserror::Error)]
    pub enum ResourceLoadError {
        /// The resource source string is not a valid URL.
        #[error("invalid resource URL: {0}")]
        InvalidUrl(#[from] url::ParseError),
        /// A `file://` URL did not map to a valid local filesystem path.
        #[error("Invalid file resource path")]
        InvalidFilePath,
        /// Opening or reading a local resource file failed.
        #[error("Unable to read resource file: {0}")]
        ReadFile(#[source] std::io::Error),
        /// A local resource file exceeded the maximum allowed size.
        #[error("resource file exceeds maximum {max_bytes} bytes")]
        FileTooLarge {
            /// Configured ceiling in bytes.
            max_bytes: usize,
        },
        /// The URL scheme is neither `file`, `http`, nor `https`.
        #[error("unsupported resource scheme {0}")]
        UnsupportedScheme(String),
        /// The remote URL carried embedded username/password userinfo.
        #[error("resource URL must not contain userinfo credentials")]
        UserinfoNotAllowed,
        /// The remote URL host was rejected by `rings-network-policy`.
        #[error("resource URL blocked by network policy: {0}")]
        NetworkPolicy(#[from] rings_network_policy::PublicHostError),
        /// The remote URL lacked a host component.
        #[error("resource URL missing host")]
        MissingHost,
        /// The remote URL lacked a known or explicit port.
        #[error("resource URL missing port")]
        MissingPort,
        /// DNS resolution for the remote host timed out.
        #[error("timed out resolving resource host")]
        ResolveTimeout,
        /// DNS resolution for the remote host failed.
        #[error("failed to resolve resource host: {0}")]
        ResolveFailed(#[source] std::io::Error),
        /// DNS resolution returned no addresses or a non-public IP address.
        #[error("resource URL resolved to a non-public IP address")]
        NonPublicAddress,
        /// Building the outbound HTTP client failed.
        #[error("failed to build HTTP client: {0}")]
        HttpClientBuild(#[source] reqwest::Error),
        /// Fetching or streaming the remote resource failed.
        #[error("failed to load resource from {source_url}: {error}")]
        FetchFailed {
            /// Resource URL requested by the caller.
            source_url: String,
            /// Underlying HTTP transport or status error.
            #[source]
            error: reqwest::Error,
        },
        /// The remote server advertised a `Content-Length` above the ceiling.
        #[error("remote resource length {length} exceeds maximum {max_bytes} bytes")]
        RemoteContentLengthTooLarge {
            /// Advertised `Content-Length` header value.
            length: u64,
            /// Configured ceiling in bytes.
            max_bytes: usize,
        },
        /// The streamed remote response body exceeded the ceiling.
        #[error("remote resource exceeds maximum {max_bytes} bytes")]
        RemoteBodyTooLarge {
            /// Configured ceiling in bytes.
            max_bytes: usize,
        },
        /// Deserializing the JSON resource payload failed.
        #[error("failed to decode resource JSON: {0}")]
        DecodeJson(#[from] serde_json::Error),
    }

    /// Load config from local file or remote url.
    /// To use this trait, derive DeserializeOwned then implement this trait.
    #[async_trait]
    pub trait ResourceLoader {
        /// Load config from local file or remote url.
        async fn load(source: &str) -> std::result::Result<Self, ResourceLoadError>
        where Self: Sized + DeserializeOwned {
            let url = Url::parse(source)?;

            if url.scheme() == "file" {
                let path = url
                    .to_file_path()
                    .map_err(|_| ResourceLoadError::InvalidFilePath)?;
                let file = std::fs::File::open(path).map_err(ResourceLoadError::ReadFile)?;
                let mut bytes = Vec::new();
                file.take((MAX_RESOURCE_BYTES as u64).saturating_add(1))
                    .read_to_end(&mut bytes)
                    .map_err(ResourceLoadError::ReadFile)?;
                if bytes.len() > MAX_RESOURCE_BYTES {
                    return Err(ResourceLoadError::FileTooLarge {
                        max_bytes: MAX_RESOURCE_BYTES,
                    });
                }
                return Ok(serde_json::from_slice(&bytes)?);
            }

            if !matches!(url.scheme(), "http" | "https") {
                return Err(ResourceLoadError::UnsupportedScheme(
                    url.scheme().to_string(),
                ));
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err(ResourceLoadError::UserinfoNotAllowed);
            }
            rings_network_policy::validate_public_url_host(&url)?;
            let host = url.host_str().ok_or(ResourceLoadError::MissingHost)?;
            let port = url
                .port_or_known_default()
                .ok_or(ResourceLoadError::MissingPort)?;
            let resolved: Vec<std::net::SocketAddr> = tokio::time::timeout(
                RESOURCE_FETCH_TIMEOUT,
                tokio::net::lookup_host((host, port)),
            )
            .await
            .map_err(|_| ResourceLoadError::ResolveTimeout)?
            .map_err(ResourceLoadError::ResolveFailed)?
            .collect();
            if resolved.is_empty()
                || resolved
                    .iter()
                    .any(|addr| !rings_network_policy::is_public_ip(addr.ip()))
            {
                return Err(ResourceLoadError::NonPublicAddress);
            }

            rings_rpc::jsonrpc::ensure_default_tls_provider();
            let mut builder = reqwest::Client::builder()
                .timeout(RESOURCE_FETCH_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy();
            if matches!(url.host(), Some(url::Host::Domain(_))) {
                builder = builder.resolve_to_addrs(host, &resolved);
            }
            let client = builder
                .build()
                .map_err(ResourceLoadError::HttpClientBuild)?;
            let mut resp = client
                .get(url)
                .send()
                .await
                .map_err(|error| ResourceLoadError::FetchFailed {
                    source_url: source.to_string(),
                    error,
                })?
                .error_for_status()
                .map_err(|error| ResourceLoadError::FetchFailed {
                    source_url: source.to_string(),
                    error,
                })?;
            if let Some(len) = resp.content_length() {
                if len > MAX_RESOURCE_BYTES as u64 {
                    return Err(ResourceLoadError::RemoteContentLengthTooLarge {
                        length: len,
                        max_bytes: MAX_RESOURCE_BYTES,
                    });
                }
            }
            let mut body = Vec::new();
            while let Some(chunk) =
                resp.chunk()
                    .await
                    .map_err(|error| ResourceLoadError::FetchFailed {
                        source_url: source.to_string(),
                        error,
                    })?
            {
                if body.len().saturating_add(chunk.len()) > MAX_RESOURCE_BYTES {
                    return Err(ResourceLoadError::RemoteBodyTooLarge {
                        max_bytes: MAX_RESOURCE_BYTES,
                    });
                }
                body.extend_from_slice(&chunk);
            }
            Ok(serde_json::from_slice(&body)?)
        }
    }

    impl ResourceLoader for Seed {}
}

#[cfg(test)]
#[cfg(feature = "node")]
mod tests {
    use super::*;

    #[test]
    fn test_expand_home_with_tilde() {
        let input = "~";
        let mut expected = std::env::var("HOME").unwrap();
        expected.push('/');
        let result = expand_home(input).unwrap();
        assert_eq!(result.to_str(), Some(expected.as_str()));
    }

    #[test]
    fn test_expand_home_with_relative_path() {
        let input = "~/path/to/file.txt";
        let mut expected = std::env::var("HOME").unwrap();
        expected.push_str("/path/to/file.txt");
        let result = expand_home(input).unwrap();
        assert_eq!(result.to_str(), Some(expected.as_str()));
    }

    #[test]
    fn test_expand_home_with_absolute_path() {
        let input = "/absolute/path/to/file.txt";
        let expected = std::path::PathBuf::from(input);
        let result = expand_home(input).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn test_expand_home_with_invalid_path() {
        let input = "path/does/not/exist.txt";
        let expected = std::path::PathBuf::from(input);
        let result = expand_home(input).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn test_expand_home_with_empty_path() {
        let input = "";
        let expected = std::path::PathBuf::from("");
        let result = expand_home(input).unwrap();
        assert_eq!(result, expected);
    }
}
