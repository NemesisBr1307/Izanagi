pub mod aac;

pub use aac::{
    build_aac_lc_audio_specific_config, extract_aac_audio_specific_config, AacEncoderConfig,
    AacTrackEncoder, EncodedAacPacket, FourTrackAacEncoderSet, MfAacEncoder, SyntheticAacEncoder,
    AAC_FRAME_SAMPLES, AAC_LC_PROFILE_LEVEL_INDICATION, AUDIO_TRACK_IDS, DEFAULT_AAC_BITRATE_BPS,
    DEFAULT_AAC_PRIMING_SAMPLES,
};
