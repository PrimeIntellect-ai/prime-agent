use crate::utils_inner::stream_failure::H2Failure;

pub(crate) fn nghttp2_code_name(reason: h2::Reason) -> String {
    match reason {
        h2::Reason::NO_ERROR => "NGHTTP2_NO_ERROR",
        h2::Reason::PROTOCOL_ERROR => "NGHTTP2_PROTOCOL_ERROR",
        h2::Reason::INTERNAL_ERROR => "NGHTTP2_INTERNAL_ERROR",
        h2::Reason::FLOW_CONTROL_ERROR => "NGHTTP2_FLOW_CONTROL_ERROR",
        h2::Reason::SETTINGS_TIMEOUT => "NGHTTP2_SETTINGS_TIMEOUT",
        h2::Reason::STREAM_CLOSED => "NGHTTP2_STREAM_CLOSED",
        h2::Reason::FRAME_SIZE_ERROR => "NGHTTP2_FRAME_SIZE_ERROR",
        h2::Reason::REFUSED_STREAM => "NGHTTP2_REFUSED_STREAM",
        h2::Reason::CANCEL => "NGHTTP2_CANCEL",
        h2::Reason::COMPRESSION_ERROR => "NGHTTP2_COMPRESSION_ERROR",
        h2::Reason::CONNECT_ERROR => "NGHTTP2_CONNECT_ERROR",
        h2::Reason::ENHANCE_YOUR_CALM => "NGHTTP2_ENHANCE_YOUR_CALM",
        h2::Reason::INADEQUATE_SECURITY => "NGHTTP2_INADEQUATE_SECURITY",
        h2::Reason::HTTP_1_1_REQUIRED => "NGHTTP2_HTTP_1_1_REQUIRED",
        // `h2::Reason` is an open u32 newtype; unknown codes have no nghttp2 name, so fall back to
        // the wire number like nghttp2's own `nghttp2_strerror` does for unknown codes.
        other => return format!("NGHTTP2_UNKNOWN_{}", u32::from(other)),
    }
    .to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum H2ErrorShape {
    RemoteGoAway { code: u32 },
    RemoteReset { reason: h2::Reason },
    LibraryViolation { reason: h2::Reason },
    Io,
    Other,
}

pub(crate) fn h2_error_shape(error: &h2::Error) -> H2ErrorShape {
    if error.is_go_away() {
        if error.is_remote() {
            return H2ErrorShape::RemoteGoAway {
                code: error.reason().map_or(0, u32::from),
            };
        }
        if error.is_library() {
            return H2ErrorShape::LibraryViolation {
                reason: error.reason().unwrap_or(h2::Reason::PROTOCOL_ERROR),
            };
        }
    }
    if error.is_reset() {
        if error.is_remote() {
            return H2ErrorShape::RemoteReset {
                reason: error.reason().unwrap_or(h2::Reason::PROTOCOL_ERROR),
            };
        }
        if error.is_library() {
            return H2ErrorShape::LibraryViolation {
                reason: error.reason().unwrap_or(h2::Reason::PROTOCOL_ERROR),
            };
        }
    }
    if error.is_io() {
        return H2ErrorShape::Io;
    }
    H2ErrorShape::Other
}

pub(crate) fn classify_h2_shape(shape: &H2ErrorShape) -> H2Failure {
    match shape {
        H2ErrorShape::RemoteGoAway { code } => H2Failure::SessionClosed { code: *code },
        H2ErrorShape::RemoteReset { reason } => H2Failure::StreamReset {
            nghttp2_code: nghttp2_code_name(*reason),
        },
        H2ErrorShape::LibraryViolation { .. } | H2ErrorShape::Other => H2Failure::Protocol,
        H2ErrorShape::Io => H2Failure::Canceled,
    }
}

pub(crate) fn classify_h2_error(error: &h2::Error) -> H2Failure {
    classify_h2_shape(&h2_error_shape(error))
}

pub(crate) fn h2_error_from_chain<'a>(
    mut error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a h2::Error> {
    loop {
        if let Some(h2_error) = error.downcast_ref::<h2::Error>() {
            return Some(h2_error);
        }
        error = error.source()?;
    }
}

pub(crate) fn classify_reqwest_error(error: &reqwest::Error) -> H2Failure {
    match h2_error_from_chain(error) {
        Some(h2_error) => classify_h2_error(h2_error),
        None => H2Failure::Canceled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_classification() {
        let detail = classify_h2_shape(&H2ErrorShape::RemoteGoAway { code: 1 });
        assert_eq!(
            detail,
            H2Failure::SessionClosed { code: 1 },
            "GOAWAY(PROTOCOL_ERROR) -> Session closed with error code 1"
        );
        let detail = classify_h2_shape(&H2ErrorShape::RemoteReset {
            reason: h2::Reason::INTERNAL_ERROR,
        });
        assert_eq!(
            detail,
            H2Failure::StreamReset {
                nghttp2_code: "NGHTTP2_INTERNAL_ERROR".to_string()
            }
        );
        assert_eq!(
            classify_h2_shape(&H2ErrorShape::LibraryViolation {
                reason: h2::Reason::FRAME_SIZE_ERROR
            }),
            H2Failure::Protocol
        );
        assert_eq!(classify_h2_shape(&H2ErrorShape::Io), H2Failure::Canceled);
        assert_eq!(classify_h2_shape(&H2ErrorShape::Other), H2Failure::Protocol);
    }
}
