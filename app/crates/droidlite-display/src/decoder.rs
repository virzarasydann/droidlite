use crate::DisplayError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub trait H264Decoder: Send {
    fn name(&self) -> &'static str;
    fn decode(&mut self, nal: &[u8]) -> Result<Option<VideoFrame>, DisplayError>;
}

pub struct DecoderChain {
    decoders: Vec<Box<dyn H264Decoder>>,
    active_index: usize,
}

impl DecoderChain {
    pub fn new(decoders: Vec<Box<dyn H264Decoder>>) -> Result<Self, DisplayError> {
        if decoders.is_empty() {
            return Err(DisplayError::DecoderFailed(
                "DecoderChain requires at least one H.264 decoder".to_string(),
            ));
        }
        Ok(Self {
            decoders,
            active_index: 0,
        })
    }

    pub fn active_name(&self) -> &'static str {
        self.decoders[self.active_index].name()
    }

    pub fn decode(&mut self, nal: &[u8]) -> Result<Option<VideoFrame>, DisplayError> {
        let mut last_err = None;
        while self.active_index < self.decoders.len() {
            match self.decoders[self.active_index].decode(nal) {
                Ok(frame) => return Ok(frame),
                Err(e) => {
                    last_err = Some(e);
                    if self.active_index + 1 < self.decoders.len() {
                        self.active_index += 1;
                    } else {
                        break;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            DisplayError::DecoderFailed("All H.264 decoders failed".to_string())
        }))
    }
}

#[derive(Default)]
pub struct SoftwareFallbackDecoder;

impl H264Decoder for SoftwareFallbackDecoder {
    fn name(&self) -> &'static str {
        "software-fallback"
    }

    fn decode(&mut self, _nal: &[u8]) -> Result<Option<VideoFrame>, DisplayError> {
        Ok(None)
    }
}
