//! Writes playlists back out. The fake origin serves playlists rendered here, and the
//! round-trip property (`parse(render(p)) == p`) checks the parser against it.

use super::model::{Key, MediaPlaylist, MultivariantPlaylist};

impl MediaPlaylist {
    pub fn render(&self) -> String {
        let mut out = String::from("#EXTM3U\n");
        if let Some(version) = self.version {
            out.push_str(&format!("#EXT-X-VERSION:{version}\n"));
        }
        out.push_str(&format!("#EXT-X-TARGETDURATION:{}\n", self.target_duration));
        out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", self.media_sequence));
        if self.discontinuity_sequence > 0 {
            out.push_str(&format!(
                "#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
                self.discontinuity_sequence
            ));
        }
        if let Some(kind) = self.playlist_type {
            out.push_str(&format!("#EXT-X-PLAYLIST-TYPE:{}\n", kind.as_str()));
        }
        if self.i_frames_only {
            out.push_str("#EXT-X-I-FRAMES-ONLY\n");
        }
        if self.independent_segments {
            out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        }
        if self.low_latency {
            out.push_str("#EXT-X-PART-INF:PART-TARGET=1.0\n");
        }
        if self.skipped_segments > 0 {
            out.push_str(&format!(
                "#EXT-X-SKIP:SKIPPED-SEGMENTS={}\n",
                self.skipped_segments
            ));
        }
        let mut key: Option<&Key> = None;
        let mut map: Option<&str> = None;
        for segment in &self.segments {
            if segment.key.as_ref() != key {
                match &segment.key {
                    Some(next) => out.push_str(&format!("#EXT-X-KEY:{}\n", key_attributes(next))),
                    None => out.push_str("#EXT-X-KEY:METHOD=NONE\n"),
                }
                key = segment.key.as_ref();
            }
            if let Some(uri) = segment.map.as_deref()
                && map != Some(uri)
            {
                out.push_str(&format!("#EXT-X-MAP:URI=\"{uri}\"\n"));
                map = Some(uri);
            }
            if segment.discontinuity {
                out.push_str("#EXT-X-DISCONTINUITY\n");
            }
            if let Some(at) = segment.program_date_time {
                out.push_str(&format!("#EXT-X-PROGRAM-DATE-TIME:{at}\n"));
            }
            if let Some(range) = segment.byte_range {
                match range.offset {
                    Some(offset) => {
                        out.push_str(&format!("#EXT-X-BYTERANGE:{}@{offset}\n", range.length));
                    }
                    None => out.push_str(&format!("#EXT-X-BYTERANGE:{}\n", range.length)),
                }
            }
            if segment.gap {
                out.push_str("#EXT-X-GAP\n");
            }
            let title = segment.title.as_deref().unwrap_or_default();
            out.push_str(&format!(
                "#EXTINF:{},{title}\n{}\n",
                segment.duration, segment.uri
            ));
        }
        if self.end_list {
            out.push_str("#EXT-X-ENDLIST\n");
        }
        out
    }
}

impl MultivariantPlaylist {
    pub fn render(&self) -> String {
        let mut out = String::from("#EXTM3U\n");
        if let Some(version) = self.version {
            out.push_str(&format!("#EXT-X-VERSION:{version}\n"));
        }
        if self.independent_segments {
            out.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
        }
        for key in &self.session_keys {
            out.push_str(&format!("#EXT-X-SESSION-KEY:{}\n", key_attributes(key)));
        }
        for rendition in &self.renditions {
            let mut attributes = vec![
                format!("TYPE={}", rendition.media_type.as_str()),
                format!("GROUP-ID=\"{}\"", rendition.group_id),
                format!("NAME=\"{}\"", rendition.name),
            ];
            if let Some(language) = &rendition.language {
                attributes.push(format!("LANGUAGE=\"{language}\""));
            }
            attributes.push(format!("DEFAULT={}", yes_no(rendition.default)));
            attributes.push(format!("AUTOSELECT={}", yes_no(rendition.autoselect)));
            if let Some(uri) = &rendition.uri {
                attributes.push(format!("URI=\"{uri}\""));
            }
            out.push_str(&format!("#EXT-X-MEDIA:{}\n", attributes.join(",")));
        }
        for variant in &self.variants {
            let mut attributes = Vec::new();
            if let Some(bandwidth) = variant.bandwidth {
                attributes.push(format!("BANDWIDTH={bandwidth}"));
            }
            if let Some(average) = variant.average_bandwidth {
                attributes.push(format!("AVERAGE-BANDWIDTH={average}"));
            }
            if let Some(codecs) = &variant.codecs {
                attributes.push(format!("CODECS=\"{codecs}\""));
            }
            if let Some(resolution) = variant.resolution {
                attributes.push(format!(
                    "RESOLUTION={}x{}",
                    resolution.width, resolution.height
                ));
            }
            if let Some(rate) = variant.frame_rate {
                attributes.push(format!("FRAME-RATE={rate}"));
            }
            for (name, value) in [
                ("AUDIO", &variant.audio),
                ("VIDEO", &variant.video),
                ("SUBTITLES", &variant.subtitles),
            ] {
                if let Some(value) = value {
                    attributes.push(format!("{name}=\"{value}\""));
                }
            }
            match variant.closed_captions.as_deref() {
                Some("NONE") => attributes.push("CLOSED-CAPTIONS=NONE".to_owned()),
                Some(group) => attributes.push(format!("CLOSED-CAPTIONS=\"{group}\"")),
                None => {}
            }
            out.push_str(&format!(
                "#EXT-X-STREAM-INF:{}\n{}\n",
                attributes.join(","),
                variant.uri
            ));
        }
        for stream in &self.i_frame_streams {
            match stream.bandwidth {
                Some(bandwidth) => out.push_str(&format!(
                    "#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH={bandwidth},URI=\"{}\"\n",
                    stream.uri
                )),
                None => out.push_str(&format!(
                    "#EXT-X-I-FRAME-STREAM-INF:URI=\"{}\"\n",
                    stream.uri
                )),
            }
        }
        out
    }
}

fn key_attributes(key: &Key) -> String {
    let mut attributes = vec![format!("METHOD={}", key.method.as_str())];
    if let Some(uri) = &key.uri {
        attributes.push(format!("URI=\"{uri}\""));
    }
    if let Some(format) = &key.key_format {
        attributes.push(format!("KEYFORMAT=\"{format}\""));
    }
    attributes.join(",")
}

fn yes_no(value: bool) -> &'static str {
    if value { "YES" } else { "NO" }
}
