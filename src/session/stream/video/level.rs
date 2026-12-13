//! Correcting the level a stream claims in its parameter sets.
//!
//! pixelforge chooses the level a stream needs, capped at the highest level
//! the device says it encodes (`maxLevelIdc`). RADV reports 0 there, so every
//! stream claims level 1.0. Software and VAAPI decoders don't care, but
//! hardware decoders on phones and TVs size their buffers from the level, or
//! refuse a stream that exceeds it.
//!
//! This rewrites the level in H.264 SPSs and H.265 VPSs/SPSs, with the same
//! rules pixelforge uses, but only where the stream claims less than it needs.
//! Streams from drivers that report their levels properly pass unchanged.

use crate::session::stream::video::VideoFormat;

/// What the stream is, for choosing its level.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamShape {
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	/// Bits per second.
	pub bitrate: u64,
}

/// Fix the level in the parameter sets of `data` (Annex B), if any claims
/// less than the stream needs. Returns whether anything changed.
pub(crate) fn fix_level(data: &mut Vec<u8>, format: VideoFormat, shape: StreamShape) -> bool {
	let nals = nal_ranges(data);
	let mut out: Option<Vec<u8>> = None;
	let mut copied = 0;
	for (start, end) in nals {
		let nal = &data[start..end];
		let patched = match format {
			VideoFormat::H264 => patch_h264(nal, shape),
			VideoFormat::Hevc => patch_h265(nal, shape),
			VideoFormat::Av1 => None,
		};
		if let Some(patched) = patched {
			let out = out.get_or_insert_with(|| Vec::with_capacity(data.len() + 8));
			out.extend_from_slice(&data[copied..start]);
			out.extend_from_slice(&patched);
			copied = end;
		}
	}
	match out {
		Some(mut out) => {
			out.extend_from_slice(&data[copied..]);
			*data = out;
			true
		},
		None => false,
	}
}

/// The byte ranges of the NAL units (without start codes) in an Annex B
/// stream.
fn nal_ranges(data: &[u8]) -> Vec<(usize, usize)> {
	let mut starts = Vec::new();
	let mut i = 0;
	while i + 3 <= data.len() {
		if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
			starts.push(i + 3);
			i += 3;
		} else {
			i += 1;
		}
	}
	let mut ranges = Vec::with_capacity(starts.len());
	for (n, &start) in starts.iter().enumerate() {
		let mut end = starts.get(n + 1).map_or(data.len(), |next| next - 3);
		// A 4-byte start code's leading zero, and trailing zeros, belong to
		// no NAL unit.
		while end > start && data[end - 1] == 0 {
			end -= 1;
		}
		ranges.push((start, end));
	}
	ranges
}

/// NAL unit payload → RBSP (emulation prevention bytes removed).
fn unescape(nal: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(nal.len());
	let mut zeros = 0;
	for &b in nal {
		if zeros >= 2 && b == 3 {
			zeros = 0;
			continue;
		}
		zeros = if b == 0 { zeros + 1 } else { 0 };
		out.push(b);
	}
	out
}

/// RBSP → NAL unit payload (emulation prevention bytes inserted).
fn escape(rbsp: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(rbsp.len() + 4);
	let mut zeros = 0;
	for &b in rbsp {
		if zeros >= 2 && b <= 3 {
			out.push(3);
			zeros = 0;
		}
		zeros = if b == 0 { zeros + 1 } else { 0 };
		out.push(b);
	}
	out
}

/// Reads exp-Golomb coded fields.
struct Bits<'a> {
	data: &'a [u8],
	pos: usize,
}

impl Bits<'_> {
	fn bit(&mut self) -> Option<u32> {
		let byte = *self.data.get(self.pos / 8)?;
		let bit = (byte >> (7 - self.pos % 8)) & 1;
		self.pos += 1;
		Some(u32::from(bit))
	}

	fn bits(&mut self, n: u32) -> Option<u32> {
		(0..n).try_fold(0, |v, _| Some((v << 1) | self.bit()?))
	}

	fn ue(&mut self) -> Option<u32> {
		let mut zeros = 0;
		while self.bit()? == 0 {
			zeros += 1;
			if zeros > 31 {
				return None;
			}
		}
		Some((1u32 << zeros) - 1 + self.bits(zeros)?)
	}

	fn se(&mut self) -> Option<i32> {
		let v = self.ue()?;
		Some(if v % 2 == 1 {
			v.div_ceil(2) as i32
		} else {
			-((v / 2) as i32)
		})
	}
}

// H.264, Table A-1: (level_idc, MaxMBPS, MaxFS, MaxDpbMbs, MaxBR in 1000 bit/s).
const H264_LEVELS: [(u8, u64, u64, u64, u64); 17] = [
	(10, 1_485, 99, 396, 64),
	(11, 3_000, 396, 900, 192),
	(12, 6_000, 396, 2_376, 384),
	(13, 11_880, 396, 2_376, 768),
	(20, 11_880, 396, 2_376, 2_000),
	(21, 19_800, 792, 4_752, 4_000),
	(22, 20_250, 1_620, 8_100, 4_000),
	(30, 40_500, 1_620, 8_100, 10_000),
	(31, 108_000, 3_600, 18_000, 14_000),
	(32, 216_000, 5_120, 20_480, 20_000),
	(40, 245_760, 8_192, 32_768, 20_000),
	(41, 245_760, 8_192, 32_768, 50_000),
	(42, 522_240, 8_704, 34_816, 50_000),
	(50, 589_824, 22_080, 110_400, 135_000),
	(51, 983_040, 36_864, 184_320, 240_000),
	(52, 2_073_600, 36_864, 184_320, 240_000),
	(60, 4_177_920, 139_264, 696_320, 240_000),
];
/// pixelforge writes at least level 4.1.
const H264_LOWEST: u8 = 41;

/// The H.264 level a stream needs: as pixelforge chooses it, from 4.1 up.
fn h264_level(shape: StreamShape, profile_idc: u8, dpb_frames: u64) -> u8 {
	let w = u64::from(shape.width.div_ceil(16));
	let h = u64::from(shape.height.div_ceil(16));
	let fs = w * h;
	// High profiles' cpbBrVclFactor (Table A-2).
	let factor = if profile_idc == 244 { 4000 } else { 1250 };
	H264_LEVELS
		.iter()
		.filter(|l| l.0 >= H264_LOWEST)
		.find(|&&(_, max_mbps, max_fs, max_dpb_mbs, max_br)| {
			let max_side = ((8 * max_fs) as f64).sqrt() as u64;
			fs <= max_fs
				&& w <= max_side
				&& h <= max_side
				&& fs * u64::from(shape.fps) <= max_mbps
				&& dpb_frames * fs <= max_dpb_mbs
				&& shape.bitrate <= max_br * factor
		})
		.map_or(62, |l| l.0)
}

/// An SPS (nal_unit_type 7) with its level raised, if it claims too little.
fn patch_h264(nal: &[u8], shape: StreamShape) -> Option<Vec<u8>> {
	if nal.len() < 4 || nal[0] & 0x1f != 7 {
		return None;
	}
	let rbsp = unescape(&nal[1..]);
	let profile_idc = rbsp[0];
	let level_idc = rbsp[2];
	let mut bits = Bits { data: &rbsp, pos: 24 };
	let max_num_ref_frames = (|| {
		bits.ue()?; // seq_parameter_set_id
		if matches!(
			profile_idc,
			100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
		) {
			if bits.ue()? == 3 {
				bits.bit()?; // separate_colour_plane_flag
			}
			bits.ue()?; // bit_depth_luma_minus8
			bits.ue()?; // bit_depth_chroma_minus8
			bits.bit()?; // qpprime_y_zero_transform_bypass_flag
			if bits.bit()? == 1 {
				return None; // Scaling matrices: not written by pixelforge.
			}
		}
		bits.ue()?; // log2_max_frame_num_minus4
		match bits.ue()? {
			0 => {
				bits.ue()?; // log2_max_pic_order_cnt_lsb_minus4
			},
			1 => {
				bits.bit()?;
				bits.se()?;
				bits.se()?;
				for _ in 0..bits.ue()? {
					bits.se()?;
				}
			},
			_ => {},
		}
		bits.ue()
	})()?;
	let needed = h264_level(shape, profile_idc, u64::from(max_num_ref_frames.max(1)));
	if level_idc >= needed {
		return None;
	}
	tracing::debug!("H.264 SPS says level {level_idc}; the stream needs {needed}. Correcting it.");
	// level_idc follows two fixed bytes that can't hold emulation prevention
	// (profile_idc isn't 0), so it is at the same place in the NAL unit.
	let mut patched = nal.to_vec();
	patched[3] = needed;
	Some(patched)
}

// H.265, Tables A.8 and A.9: (general_level_idc, MaxLumaPs, MaxLumaSr).
const H265_LEVELS: [(u8, u64, u64); 6] = [
	(153, 8_912_896, 534_773_760),    // 5.1
	(156, 8_912_896, 1_069_547_520),  // 5.2
	(180, 35_651_584, 1_069_547_520), // 6.0
	(183, 35_651_584, 2_139_095_040), // 6.1
	(186, 35_651_584, 4_278_190_080), // 6.2
	(186, u64::MAX, u64::MAX),
];

/// The H.265 level a stream needs: as pixelforge chooses it, from 5.1 up.
fn h265_level(shape: StreamShape) -> u8 {
	let w = u64::from(shape.width.next_multiple_of(8));
	let h = u64::from(shape.height.next_multiple_of(8));
	let ps = w * h;
	H265_LEVELS
		.iter()
		.find(|&&(_, max_ps, max_sr)| {
			let max_side = ((8 * max_ps.min(1 << 40)) as f64).sqrt() as u64;
			ps <= max_ps && w <= max_side && h <= max_side && ps * u64::from(shape.fps) <= max_sr
		})
		.map_or(186, |l| l.0)
}

/// A VPS (32) or SPS (33) with general_level_idc raised, if it claims too
/// little.
fn patch_h265(nal: &[u8], shape: StreamShape) -> Option<Vec<u8>> {
	if nal.len() < 3 {
		return None;
	}
	let nal_type = (nal[0] >> 1) & 0x3f;
	// Bytes of the RBSP (after the 2-byte header) before general_level_idc:
	// the VPS's 4 bytes of fields, or the SPS's 1, then profile_tier_level's
	// 11 (profile space/tier/idc, 32 compatibility flags, 48 constraint bits).
	let offset = match nal_type {
		32 => 4 + 11,
		33 => 1 + 11,
		_ => return None,
	};
	let mut rbsp = unescape(&nal[2..]);
	let level = *rbsp.get(offset)?;
	let needed = h265_level(shape);
	if level >= needed {
		return None;
	}
	tracing::debug!(
		"H.265 {} says level {level}; the stream needs {needed}. Correcting it.",
		if nal_type == 32 { "VPS" } else { "SPS" }
	);
	rbsp[offset] = needed;
	let mut patched = nal[..2].to_vec();
	patched.extend(escape(&rbsp));
	Some(patched)
}

#[cfg(test)]
mod tests {
	use super::*;

	const SHAPE_1080P60: StreamShape = StreamShape {
		width: 1920,
		height: 1080,
		fps: 60,
		bitrate: 20_000_000,
	};

	#[test]
	fn escaping_round_trips() {
		let rbsp = [0x60, 0, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 0x99];
		let nal = escape(&rbsp);
		assert_eq!(nal, [0x60, 0, 0, 3, 0, 0, 3, 0, 1, 0, 0, 3, 2, 0, 0, 3, 3, 0x99]);
		assert_eq!(unescape(&nal), rbsp);
	}

	#[test]
	fn levels_match_pixelforges_rules() {
		assert_eq!(h264_level(SHAPE_1080P60, 100, 1), 42);
		// More references need a bigger DPB: level 5.1 holds 22 1080p frames.
		assert_eq!(h264_level(SHAPE_1080P60, 100, 16), 51);
		let k4 = StreamShape {
			width: 3840,
			height: 2160,
			fps: 60,
			bitrate: 80_000_000,
		};
		assert_eq!(h264_level(k4, 100, 1), 52);
		assert_eq!(h265_level(SHAPE_1080P60), 153);
		assert_eq!(h265_level(k4), 153);
		assert_eq!(h265_level(StreamShape { fps: 120, ..k4 }), 156);
	}

	#[test]
	fn raises_a_low_h265_level_in_vps_and_sps() {
		// A VPS and SPS as RADV/pixelforge write them for 2512x1440, level 1.0.
		let stream = [
			0, 0, 0, 1, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0, 0, 0x03, 0, 0x90, 0, 0, 0x03, 0, 0, 0x03, 0,
			0x1e, 0x95, 0x98, 0x09, // VPS
			0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 0x03, 0, 0x90, 0, 0, 0x03, 0, 0, 0x03, 0, 0x1e, 0xa0, 0x01,
			0x3a, // SPS
			0, 0, 1, 0x26, 0x01, 0xaf, // a slice
		];
		let mut data = stream.to_vec();
		assert!(fix_level(&mut data, VideoFormat::Hevc, SHAPE_1080P60));
		let nals = nal_ranges(&data);
		assert_eq!(nals.len(), 3);
		let vps = unescape(&data[nals[0].0 + 2..nals[0].1]);
		let sps = unescape(&data[nals[1].0 + 2..nals[1].1]);
		assert_eq!(vps[15], 153);
		assert_eq!(sps[12], 153);
		// The slice is untouched.
		assert_eq!(&data[nals[2].0..nals[2].1], &[0x26, 0x01, 0xaf]);
		// Fixed once, nothing to do the second time.
		assert!(!fix_level(&mut data, VideoFormat::Hevc, SHAPE_1080P60));
	}

	#[test]
	fn leaves_a_sufficient_level_alone() {
		let mut data = vec![
			0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 0x03, 0, 0x90, 0, 0, 0x03, 0, 0, 0x03, 0, 0x99, 0xa0,
		];
		let before = data.clone();
		assert!(!fix_level(&mut data, VideoFormat::Hevc, SHAPE_1080P60));
		assert_eq!(data, before);
	}
}
