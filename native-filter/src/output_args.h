#pragma once

#include <string>

// Pure command-line helpers shared by the filter and the argument tests.
//
// MMD hands the filter sRGB frames. The only RGB->YUV conversion in the whole
// chain happens inside ffmpeg, and swscale's default is BT.601 whenever the
// source frames carry no colour description (rawvideo always does not). The
// encoded stream then has no VUI/colr colour description either, so every
// player and NLE has to guess: the ffmpeg family guesses BT.601 and looks
// right, while BT.709-guessing consumers (Premiere, After Effects, Resolve,
// Windows, browsers) render a hue shift of up to ~19 code values on saturated
// colours. Both halves are fixed here: convert with BT.709 and label the
// output so nobody has to guess.
namespace output_args {

// ffmpeg's 'scale' filter, restricted to the colour conversion, followed by
// 'setparams' which stamps the resolved colour properties onto the frames.
// Both halves are needed:
//   * scale/out_color_matrix is what actually converts with BT.709 instead of
//     swscale's BT.601 default;
//   * setparams is what makes the values reach the bitstream. The codec-level
//     -color_primaries/-color_trc options are silently dropped by libx264, so
//     without it the stream still says "unknown" and players keep guessing.
// Keep this inside the single -vf chain: a second -vf replaces the first one
// and would drop vflip with it.
inline const wchar_t* ScaleFilter()
{
    return L"scale=out_color_matrix=bt709:out_range=tv,"
           L"setparams=color_primaries=bt709:color_trc=bt709:"
           L"colorspace=bt709:range=tv";
}

// Codec-level mirror of the same values. The filter chain above is what lands
// in the bitstream; these options cover encoders that read the codec context
// instead of the frames (NVENC/QSV/AMF builds differ here), so keep both.
inline std::wstring ColorArgs()
{
    return L" -colorspace bt709 -color_primaries bt709 -color_trc bt709"
           L" -color_range tv";
}

// Builds the one and only -vf chain for an output stream.
//   bottomUp  DIB rows are stored bottom-up and must be flipped
//   lossless  the codec keeps RGB (ffv1/utvideo/...), so there is no matrix to
//             describe and forcing one would introduce the conversion we are
//             trying to avoid
//   qsv       the hardware filter chain must end with format/hwupload
inline std::wstring VideoFilterChain(bool bottomUp, bool lossless, bool qsv)
{
    std::wstring vf;
    if (bottomUp) {
        vf = L"vflip";
    }
    if (!lossless) {
        if (!vf.empty()) {
            vf += L",";
        }
        vf += ScaleFilter();
    }
    if (qsv) {
        if (!vf.empty()) {
            vf += L",";
        }
        vf += L"format=nv12,hwupload=extra_hw_frames=64";
    }
    return vf;
}

// True when a single encode must feed both the requested container and the
// MMD-side AVI stream. Only containers that cannot be written directly reach
// this point (mp4/m4v); matroska/mov/webm are muxed directly further up, and
// an empty path means "keep the AVI only".
inline bool UsesTeeMuxer(const std::wstring& extraPath,
                         const std::wstring& containerFormat,
                         const std::wstring& outMux)
{
    return !extraPath.empty() && containerFormat != outMux;
}

} // namespace output_args
