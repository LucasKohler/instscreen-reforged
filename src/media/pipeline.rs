//! Portable video presets.

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Preset {
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
}

impl Preset {
    pub const ALL: [(&'static str, Preset); 4] = [
        (
            "720p · 30",
            Preset {
                height: 720,
                fps: 30,
                kbps: 2500,
            },
        ),
        (
            "720p · 60",
            Preset {
                height: 720,
                fps: 60,
                kbps: 4000,
            },
        ),
        (
            "1080p · 60",
            Preset {
                height: 1080,
                fps: 60,
                kbps: 6000,
            },
        ),
        (
            "1440p · 60",
            Preset {
                height: 1440,
                fps: 60,
                kbps: 10000,
            },
        ),
    ];
}
