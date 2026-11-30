#pragma once

#include <string>

namespace rate_control {

// nvencLegacyCbr mirrors the standalone '-cbr' flag: FFmpeg 7 exposes it,
// FFmpeg 8 removed it in favour of '-cbr_padding' only. Callers pass the result
// of a capability probe so one build serves both release lines.
inline std::wstring BuildArgs(const std::wstring& codec, long bitrate,
                              bool cbr, bool nvencCbrPadding,
                              bool nvencLegacyCbr = true)
{
    if (bitrate <= 0) {
        return std::wstring();
    }

    const bool nvenc = codec.find(L"nvenc") != std::wstring::npos;
    const bool qsv = codec.find(L"qsv") != std::wstring::npos;
    const bool amf = codec.find(L"amf") != std::wstring::npos;
    const bool software = !nvenc && !qsv && !amf;
    const long maxrate = cbr ? bitrate : bitrate + bitrate / 2;
    // One second of video. A two-second VBV lets a short clip (MMD renders are
    // often a handful of seconds) spend most of its run at maxrate, which is
    // what users measured as "the bitrate is above the value I set". CBR keeps
    // the wider buffer because the HRD/filler path needs the headroom.
    const long bufferSize = cbr ? bitrate * 2 : bitrate;
    std::wstring args = L" -b:v " + std::to_wstring(bitrate);

    if (cbr) {
        args += L" -minrate " + std::to_wstring(bitrate) +
                L" -maxrate " + std::to_wstring(maxrate) +
                L" -bufsize " + std::to_wstring(bufferSize);
        if (nvenc) {
            args += L" -rc cbr";
            if (nvencLegacyCbr) {
                args += L" -cbr 1";
            }
            args += L" -strict_gop 1";
            if (nvencCbrPadding) {
                args += L" -cbr_padding 1";
            }
        } else if (amf) {
            args += L" -rc cbr -enforce_hrd 1 -filler_data 1";
        } else if (qsv) {
            args += L" -low_delay_brc 1";
        }

        if (software && codec.find(L"264") != std::wstring::npos) {
            args += L" -x264-params nal-hrd=cbr:filler=1";
        } else if (software && (codec.find(L"265") != std::wstring::npos ||
                                codec.find(L"hevc") != std::wstring::npos)) {
            const long bitrateKbps = bitrate / 1000;
            const long maxrateKbps = maxrate / 1000;
            const long bufferKbps = bufferSize / 1000;
            args += L" -x265-params bitrate=" + std::to_wstring(bitrateKbps) +
                    L":vbv-maxrate=" + std::to_wstring(maxrateKbps) +
                    L":vbv-bufsize=" + std::to_wstring(bufferKbps) +
                    L":hrd=1:strict-cbr=1";
        }
    } else {
        args += L" -maxrate " + std::to_wstring(maxrate) +
                L" -bufsize " + std::to_wstring(bufferSize);
        if (nvenc) {
            args += L" -rc vbr";
        } else if (amf) {
            args += L" -rc vbr_peak";
        }
        if (software && (codec.find(L"265") != std::wstring::npos ||
                         codec.find(L"hevc") != std::wstring::npos)) {
            const long bitrateKbps = bitrate / 1000;
            const long maxrateKbps = maxrate / 1000;
            const long bufferKbps = bufferSize / 1000;
            args += L" -x265-params bitrate=" + std::to_wstring(bitrateKbps) +
                    L":vbv-maxrate=" + std::to_wstring(maxrateKbps) +
                    L":vbv-bufsize=" + std::to_wstring(bufferKbps);
        }
    }
    return args;
}

} // namespace rate_control
