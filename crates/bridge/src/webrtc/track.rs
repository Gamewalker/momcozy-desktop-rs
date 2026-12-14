//! Port of pkg/webrtc/track.go: the local track a sendrecv transceiver starts
//! with. It binds to the first negotiated codec; the bridge replaces it with
//! the backchannel track once the camera's audio arrives.
use std::any::Any;

use async_trait::async_trait;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecParameters, RTPCodecType};
use webrtc::track::track_local::{TrackLocal, TrackLocalContext};

pub(crate) struct Track {
    kind: RTPCodecType,
    id: String,
    stream_id: String,
}

impl Track {
    pub(crate) fn new(kind: RTPCodecType) -> Self {
        Track {
            kind,
            id: format!("go2rtc-{kind}"),
            stream_id: "go2rtc".to_string(),
        }
    }
}

#[async_trait]
impl TrackLocal for Track {
    async fn bind(&self, t: &TrackLocalContext) -> webrtc::error::Result<RTCRtpCodecParameters> {
        Ok(t.codec_parameters().first().cloned().unwrap_or_default())
    }

    async fn unbind(&self, _t: &TrackLocalContext) -> webrtc::error::Result<()> {
        Ok(())
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn rid(&self) -> Option<&str> {
        None
    }

    fn stream_id(&self) -> &str {
        &self.stream_id
    }

    fn kind(&self) -> RTPCodecType {
        self.kind
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
