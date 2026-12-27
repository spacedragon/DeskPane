#[cfg(windows)]
pub mod d3d11_ayuv;
#[cfg(windows)]
pub mod d3d11_nv12;
#[cfg(all(windows, test))]
mod cursor_tests;

/// Target YCbCr color matrix for BGRA -> NV12 Full-Range (`420f`) GPU conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMatrix {
    /// BT.601 Full-Range (`420f`): exact inverse of `gpui_platform_apple`'s hardcoded BT.601 Metal shader
    /// for 100% color-accurate RGB text/UI reproduction without forking `gpui-kit`.
    #[default]
    Bt601FullRange,
    /// Standard HD/4K BT.709 Full-Range (`420f`) for standard video decoders.
    Bt709FullRange,
}

impl ColorMatrix {
    pub fn for_client_capabilities(gpui_bt601_surface: bool) -> Self {
        if gpui_bt601_surface {
            Self::Bt601FullRange
        } else {
            Self::Bt709FullRange
        }
    }

    /// ISO/IEC 23091-4 / H.265 / H.264 VUI `matrix_coefficients` value.
    pub fn vui_matrix_coefficients(self) -> u32 {
        match self {
            Self::Bt601FullRange => 5, // ITU-R BT.470-6 / BT.601 (625)
            Self::Bt709FullRange => 1, // ITU-R BT.709
        }
    }

    /// ISO/IEC 23091-4 VUI `colour_primaries` value.
    pub fn vui_colour_primaries(self) -> u32 {
        match self {
            Self::Bt601FullRange => 6, // SMPTE 170M / BT.601
            Self::Bt709FullRange => 1, // ITU-R BT.709
        }
    }

    /// ISO/IEC 23091-4 VUI `transfer_characteristics` value.
    pub fn vui_transfer_characteristics(self) -> u32 {
        match self {
            Self::Bt601FullRange => 6,
            Self::Bt709FullRange => 1,
        }
    }

    pub fn coefficients(self) -> YuvMatrixCoefficients {
        match self {
            // Standard JFIF / Apple Full-Range BT.601 matrix (Kr=0.299, Kb=0.114):
            // Y  =  0.299000 R + 0.587000 G + 0.114000 B
            // Cb = -0.168736 R - 0.331264 G + 0.500000 B + 0.5
            // Cr =  0.500000 R - 0.418688 G - 0.081312 B + 0.5
            Self::Bt601FullRange => YuvMatrixCoefficients {
                y_row: [0.299_000, 0.587_000, 0.114_000, 0.0],
                cb_row: [-0.168_736, -0.331_264, 0.500_000, 0.5],
                cr_row: [0.500_000, -0.418_688, -0.081_312, 0.5],
            },
            // Standard Full-Range BT.709 matrix (Kr=0.2126, Kb=0.0722):
            // Y  =  0.212600 R + 0.715200 G + 0.072200 B
            // Cb = -0.114572 R - 0.385428 G + 0.500000 B + 0.5
            // Cr =  0.500000 R - 0.454153 G - 0.045847 B + 0.5
            Self::Bt709FullRange => YuvMatrixCoefficients {
                y_row: [0.212_600, 0.715_200, 0.072_200, 0.0],
                cb_row: [-0.114_572, -0.385_428, 0.500_000, 0.5],
                cr_row: [0.500_000, -0.454_153, -0.045_847, 0.5],
            },
        }
    }
}

/// Row-major RGB -> Full-Range YCbCr [0..1] coefficients (matching the HLSL compute shader cbuffer).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct YuvMatrixCoefficients {
    pub y_row: [f32; 4],
    pub cb_row: [f32; 4],
    pub cr_row: [f32; 4],
}

impl YuvMatrixCoefficients {
    /// Reference RGB `[0..1]` -> Full-Range `YCbCr` `[0..255]` conversion used in unit tests.
    pub fn rgb_to_yuv_u8(&self, r: f32, g: f32, b: f32) -> (u8, u8, u8) {
        let y = (self.y_row[0] * r + self.y_row[1] * g + self.y_row[2] * b + self.y_row[3])
            .clamp(0.0, 1.0);
        let cb = (self.cb_row[0] * r + self.cb_row[1] * g + self.cb_row[2] * b + self.cb_row[3])
            .clamp(0.0, 1.0);
        let cr = (self.cr_row[0] * r + self.cr_row[1] * g + self.cr_row[2] * b + self.cr_row[3])
            .clamp(0.0, 1.0);
        (
            (y * 255.0).round() as u8,
            (cb * 255.0).round() as u8,
            (cr * 255.0).round() as u8,
        )
    }

    /// Reference RGB `[0..1]` -> packed `DXGI_FORMAT_AYUV` (`[V, U, Y, A]`) bytes matching
    /// the HLSL `BGRA -> AYUV` compute shader (`float4(cr, cb, y, 1.0)` on `R8G8B8A8_UNORM` UAV).
    pub fn rgb_to_ayuv_bytes(&self, r: f32, g: f32, b: f32) -> [u8; 4] {
        let (y, cb, cr) = self.rgb_to_yuv_u8(r, g, b);
        [cr, cb, y, 255]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt601_full_range_matrix_roundtrips_with_gpui_shader_inverse() {
        let coeffs = ColorMatrix::Bt601FullRange.coefficients();
        // Pure white -> (255, 128, 128), pure black -> (0, 128, 128).
        assert_eq!(coeffs.rgb_to_yuv_u8(1.0, 1.0, 1.0), (255, 128, 128));
        assert_eq!(coeffs.rgb_to_yuv_u8(0.0, 0.0, 0.0), (0, 128, 128));

        // GPUI metal shader inverse (BT.601 Full-Range):
        // R = Y + 1.402 * (Cr - 0.5)
        // G = Y - 0.344136 * (Cb - 0.5) - 0.714136 * (Cr - 0.5)
        // B = Y + 1.772 * (Cb - 0.5)
        for &(r, g, b) in &[
            (1.0f32, 0.0f32, 0.0f32),
            (0.0, 1.0, 0.0),
            (0.0, 0.0, 1.0),
            (0.25, 0.55, 0.85),
        ] {
            let (yu, cbu, cru) = coeffs.rgb_to_yuv_u8(r, g, b);
            let y = f32::from(yu) / 255.0;
            let cb = f32::from(cbu) / 255.0 - 0.5;
            let cr = f32::from(cru) / 255.0 - 0.5;
            let rr = (y + 1.402 * cr).clamp(0.0, 1.0);
            let gg = (y - 0.344_136 * cb - 0.714_136 * cr).clamp(0.0, 1.0);
            let bb = (y + 1.772 * cb).clamp(0.0, 1.0);
            assert!((rr - r).abs() < 0.015, "R mismatch: {rr} vs {r}");
            assert!((gg - g).abs() < 0.015, "G mismatch: {gg} vs {g}");
            assert!((bb - b).abs() < 0.015, "B mismatch: {bb} vs {b}");
        }
    }

    #[test]
    fn color_matrix_selection_matches_capabilities() {
        assert_eq!(
            ColorMatrix::for_client_capabilities(true),
            ColorMatrix::Bt601FullRange
        );
        assert_eq!(
            ColorMatrix::for_client_capabilities(false),
            ColorMatrix::Bt709FullRange
        );
        assert_eq!(ColorMatrix::Bt601FullRange.vui_matrix_coefficients(), 5);
        assert_eq!(ColorMatrix::Bt709FullRange.vui_matrix_coefficients(), 1);
    }

    #[test]
    fn ayuv_444_packing_preserves_full_resolution_chroma_for_both_matrices() {
        // Pure red and pure cyan adjacent pixels (worst case for 4:2:0 subsampling).
        let bt601 = ColorMatrix::Bt601FullRange.coefficients();
        let red_ayuv = bt601.rgb_to_ayuv_bytes(1.0, 0.0, 0.0);
        // DXGI_FORMAT_AYUV little-endian byte order: [V(Cr), U(Cb), Y, A].
        assert_eq!(red_ayuv[3], 255);
        assert!(red_ayuv[0] >= 254, "Cr should be near 255 for pure red: {red_ayuv:?}");
        assert!((red_ayuv[1] as i32 - 85).abs() <= 1, "Cb mismatch: {red_ayuv:?}");
        assert!((red_ayuv[2] as i32 - 76).abs() <= 1, "Y mismatch: {red_ayuv:?}");

        let cyan_ayuv = bt601.rgb_to_ayuv_bytes(0.0, 1.0, 1.0);
        assert_eq!(cyan_ayuv[3], 255);
        assert!(cyan_ayuv[0] <= 1, "Cr should be near 0 for pure cyan: {cyan_ayuv:?}");

        // Round-trip both BT.601 and BT.709 through their exact full-range inverses.
        for (matrix, [rv, gu, gv, bu]) in [
            (ColorMatrix::Bt601FullRange, [1.402f32, 0.344_136, 0.714_136, 1.772]),
            (ColorMatrix::Bt709FullRange, [1.574_8f32, 0.187_324, 0.468_124, 1.855_6]),
        ] {
            let coeffs = matrix.coefficients();
            for &(r, g, b) in &[
                (1.0f32, 0.0f32, 0.0f32),
                (0.0, 1.0, 0.0),
                (0.0, 0.0, 1.0),
                (0.0, 1.0, 1.0),
                (1.0, 0.0, 1.0),
                (0.95, 0.25, 0.15),
                (0.12, 0.78, 0.64),
            ] {
                let [v, u, y, a] = coeffs.rgb_to_ayuv_bytes(r, g, b);
                assert_eq!(a, 255);
                let yf = f32::from(y) / 255.0;
                let cb = f32::from(u) / 255.0 - 0.5;
                let cr = f32::from(v) / 255.0 - 0.5;
                let rr = (yf + rv * cr).clamp(0.0, 1.0);
                let gg = (yf - gu * cb - gv * cr).clamp(0.0, 1.0);
                let bb = (yf + bu * cb).clamp(0.0, 1.0);
                assert!((rr - r).abs() < 0.012, "{matrix:?} R mismatch: {rr} vs {r}");
                assert!((gg - g).abs() < 0.012, "{matrix:?} G mismatch: {gg} vs {g}");
                assert!((bb - b).abs() < 0.012, "{matrix:?} B mismatch: {bb} vs {b}");
            }
        }
    }
}
