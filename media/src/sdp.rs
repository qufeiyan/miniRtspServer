use base64::{engine::general_purpose, Engine};
use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub struct Bandwidth {
    modifier: String, // 'CT' or 'AS'
    value: u16,
}

impl From<Bandwidth> for String {
    fn from(bandwidth: Bandwidth) -> String {
        format!("{}:{}\r\n", bandwidth.modifier, bandwidth.value)
    }
}

/*
     The general form of an rtpmap attribute is:

     a=rtpmap:<payload type> <encoding name>/<clock rate>[/<encoding
     parameters>]

     For audio streams, <encoding parameters> may specify the number of
     audio channels.  This parameter may be omitted if the number of
     channels is one provided no additional parameters are needed.  For
     video streams, no encoding parameters are currently specified.

    example:
    a=rtpmap:96 H264/90000\r\n\
    a=rtpmap:97 MPEG4-GENERIC/48000/2\r\n\
*/
#[derive(Debug, Clone, Default)]
pub struct RtpMap {
    pub payload_type: u16,
    pub encoding_name: String,
    pub clock_rate: u32,
    pub encoding_param: String,
}

impl From<RtpMap> for String {
    fn from(rtp_map: RtpMap) -> Self {
        let mut res = format!(
            "{} {}/{}",
            rtp_map.payload_type, rtp_map.encoding_name, rtp_map.clock_rate
        );

        if !rtp_map.encoding_param.is_empty() {
            res = format!("{}/{}", res, rtp_map.encoding_param);
        }

        format!("{res}\r\n")
    }
}

#[derive(Debug, Clone, Default)]
pub struct H264Fmtp {
    pub payload_type: u16,
    pub packetization_mode: u8,
    pub profile_level_id: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct H265Fmtp {
    pub payload_type: u16,
    /// RFC 7798 的 profile-id / tier-flag / level-id，来自 SPS 的 profile_tier_level。
    pub profile_id: Option<u8>,
    pub tier_flag: Option<bool>,
    pub level_id: Option<u8>,
    pub vps: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

/// RFC 3640 AAC-hbr 的 fmtp 参数。
#[derive(Debug, Clone, Default)]
pub struct AacFmtp {
    pub payload_type: u16,
    pub stream_type: u8,
    pub profile_level_id: u8,
    pub mode: String,
    pub size_length: u8,
    pub index_length: u8,
    pub index_delta_length: u8,
    /// AudioSpecificConfig，SDP 里用 base64 表示。
    pub config: Vec<u8>,
}

impl From<H264Fmtp> for String {
    fn from(fmtp: H264Fmtp) -> Self {
        let profile_level_id_str = fmtp
            .profile_level_id
            .iter()
            .map(|byte| format!("{:02x}", byte))
            .collect::<Vec<String>>()
            .join("");

        let sps_str = general_purpose::STANDARD.encode(&fmtp.sps);
        let pps_str = general_purpose::STANDARD.encode(&fmtp.pps);

        let h264_fmtp = format!(
            "{} packetization-mode={}; profile-level-id={}; sprop-parameter-sets={},{}",
            fmtp.payload_type, fmtp.packetization_mode, profile_level_id_str, sps_str, pps_str
        );

        format!("{}\r\n", h264_fmtp)
    }
}

impl From<H265Fmtp> for String {
    fn from(fmtp: H265Fmtp) -> Self {
        let sps_str = general_purpose::STANDARD.encode(&fmtp.sps);
        let pps_str = general_purpose::STANDARD.encode(&fmtp.pps);
        let vps_str = general_purpose::STANDARD.encode(&fmtp.vps);

        let mut params = Vec::new();
        if let (Some(profile_id), Some(tier_flag), Some(level_id)) =
            (fmtp.profile_id, fmtp.tier_flag, fmtp.level_id)
        {
            params.push(format!("profile-id={profile_id}"));
            params.push(format!("tier-flag={}", tier_flag as u8));
            params.push(format!("level-id={level_id}"));
        }
        params.push(format!("sprop-vps={vps_str}"));
        params.push(format!("sprop-sps={sps_str}"));
        params.push(format!("sprop-pps={pps_str}"));

        let h265_fmtp = format!("{} {}", fmtp.payload_type, params.join("; "));

        format!("{}\r\n", h265_fmtp)
    }
}

impl From<AacFmtp> for String {
    fn from(fmtp: AacFmtp) -> Self {
        let config = general_purpose::STANDARD.encode(&fmtp.config);
        let aac_fmtp = format!(
            "{} streamtype={}; profile-level-id={}; mode={}; sizelength={}; indexlength={}; indexdeltalength={}; config={}",
            fmtp.payload_type,
            fmtp.stream_type,
            fmtp.profile_level_id,
            fmtp.mode,
            fmtp.size_length,
            fmtp.index_length,
            fmtp.index_delta_length,
            config
        );
        format!("{}\r\n", aac_fmtp)
    }
}

#[derive(Debug, Clone)]
pub enum Fmtp {
    H264(H264Fmtp),
    H265(H265Fmtp),
    Aac(AacFmtp),
    // Mpeg4(Mpeg4Fmtp),
}

#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    pub media_type: String,
    pub port: usize,
    pub protocol: String,
    pub fmts: Vec<u8>,
    pub bandwidth: Option<Bandwidth>,
    pub rtpmap: RtpMap,
    pub fmtp: Option<Fmtp>,
    pub attribute: HashMap<String, String>, // other attribute.
}

impl From<MediaInfo> for String {
    fn from(media_info: MediaInfo) -> Self {
        let fmts: String = media_info
            .fmts
            .iter()
            .map(|b| b.to_string())
            .collect::<Vec<String>>()
            .join(" ");

        let bandwidth: String = if let Some(bandwidth) = media_info.bandwidth {
            format!("b={}", String::from(bandwidth))
        } else {
            String::from("")
        };

        let mut res = format!(
            "m={} {} {} {}\r\n{}a=rtpmap:{}",
            media_info.media_type,
            media_info.port,
            media_info.protocol,
            fmts,
            bandwidth,
            String::from(media_info.rtpmap)
        );

        if let Some(fmtp) = media_info.fmtp {
            let fmtp_string: String = match fmtp {
                Fmtp::H264(h264_fmtp) => h264_fmtp.into(),
                Fmtp::H265(h265_fmtp) => h265_fmtp.into(),
                Fmtp::Aac(aac_fmtp) => aac_fmtp.into(),
            };
            res = format!("{}a=fmtp:{}", res, fmtp_string);
        }

        for (k, v) in media_info.attribute {
            res = format!("{res}a={k}:{v}\r\n");
        }

        res
    }
}

#[derive(Debug, Clone, Default)]
pub struct SDP {
    version: u16,

    // o=<username> <session id> <version> <network type>
    // <address type> <address>*/
    origin: String,
    session_name: String,
    connection: String,
    time: String,
    medias: Vec<MediaInfo>,
    attribute: HashMap<String, String>,
}

impl From<SDP> for String {
    fn from(sdp: SDP) -> String {
        let mut res: String = format!(
            "v={}\r\no={}\r\ns={}\r\nc={}\r\nt={}\r\n",
            sdp.version, sdp.origin, sdp.session_name, sdp.connection, sdp.time
        );

        for (k, v) in &sdp.attribute {
            res = format!("{res}a={k}:{v}\r\n");
        }

        for media_info in sdp.medias {
            res = format!("{}{}", res, String::from(media_info));
        }

        res
    }
}

impl SDP {
    pub fn new(
        session_id: String,
        ip: String,
        media_info: Vec<MediaInfo>,
        attribute: Option<HashMap<String, String>>,
    ) -> Self {
        let owner = "-";
        SDP {
            version: 0,
            origin: format!("{owner} {} {} IN IP4 {}", session_id, 0, ip),
            session_name: "seminar".to_string(),
            connection: format!("IN IP4 {}", ip),
            // unlimited time.
            time: format!("{} {}", 0, 0),
            // media_info
            medias: media_info,
            attribute: attribute.unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Fmtp;
    use super::H264Fmtp;
    use super::MediaInfo;
    use super::RtpMap;
    use super::SDP;
    use std::collections::HashMap;

    #[test]
    fn test_generate_sdp() {
        let rtpmap = RtpMap {
            payload_type: 96,
            encoding_name: "H264".to_string(),
            clock_rate: 90000,
            encoding_param: String::from(""),
        };

        let fmtp: H264Fmtp = H264Fmtp {
            payload_type: 96,
            packetization_mode: 1,
            profile_level_id: vec![0x10, 0x42, 0x30],
            ..Default::default()
        };

        let mut attribute = HashMap::new();
        attribute.insert("control".to_string(), "track0".to_string());
        let media_info = MediaInfo {
            media_type: "video".to_string(),
            port: 2007,
            protocol: "RTP/AVP".to_string(),
            fmts: vec![96],
            bandwidth: None,
            rtpmap,
            fmtp: Some(Fmtp::H264(fmtp)),
            attribute,
        };

        let sdp = SDP::new(
            "123455556".to_string(),
            "10.15.112.58".to_string(),
            vec![media_info],
            None,
        );
        // println!("sdp: {}", String::from(sdp));

        let target = "v=0\r\no=- 123455556 0 IN IP4 10.15.112.58\r\ns=seminar\r\nc=IN IP4 10.15.112.58\r\nt=0 0\r\nm=video 2007 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1; profile-level-id=104230; sprop-parameter-sets=,\r\na=control:track0\r\n";
        assert_eq!(String::from(sdp), target);
    }
}
