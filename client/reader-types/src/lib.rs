//! Presentation contracts shared by document renderers and reader controls.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReadingRulerStyle {
    Band,
    Focus,
    Underline,
    #[default]
    #[serde(other)]
    Off,
}

/// A selected voice always carries the identity required to use it.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "voice", content = "device_voice")]
pub enum NarrationVoice {
    #[default]
    Alba,
    George,
    Device(String),
    /// A model from the bundled Bokheim voice catalogue.
    Model(String),
}
