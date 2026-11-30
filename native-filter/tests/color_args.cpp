// Guards the two output bugs that shipped in 1.2.4:
//   * selecting MP4 wrote no MP4 at all (the tee condition compared the
//     container name against the elementary-stream muxer name, which never
//     matches), so users only kept the MMD-side AVI;
//   * every RGB->YUV conversion used swscale's BT.601 default and the stream
//     carried no colour description, so BT.709 consumers saw a hue shift.
//
// The checks below are about the generated command line, which is the only
// place either bug can be observed without a full DirectShow graph.

#include "output_args.h"

#include <cstdio>
#include <string>

static int g_failures = 0;

static void Expect(bool ok, const char* label, const std::wstring& actual)
{
    if (ok) {
        return;
    }
    std::printf("FAIL %s: [%ls]\n", label, actual.c_str());
    ++g_failures;
}

static int CountOf(const std::wstring& haystack, const std::wstring& needle)
{
    int n = 0;
    for (size_t at = haystack.find(needle); at != std::wstring::npos;
         at = haystack.find(needle, at + needle.size())) {
        ++n;
    }
    return n;
}

int main()
{
    using namespace output_args;

    // --- tee: the MP4 regression -------------------------------------------
    // MMD asks for MP4 + H.264/HEVC. The AVI stream muxer is always h264/hevc,
    // so the container name never equals it.
    Expect(UsesTeeMuxer(L"out.mp4", L"mp4", L"h264"), "mp4 + h264 uses tee", L"");
    Expect(UsesTeeMuxer(L"out.mp4", L"mp4", L"hevc"), "mp4 + hevc uses tee", L"");
    // No container requested: keep the AVI only, never tee.
    Expect(!UsesTeeMuxer(L"", L"", L"h264"), "empty path skips tee", L"");
    Expect(!UsesTeeMuxer(L"", L"mp4", L"h264"), "empty path skips tee (mp4)", L"");

    // --- filter chain: exactly one -vf, and it carries the matrix ----------
    const std::wstring kScale =
        L"scale=out_color_matrix=bt709:out_range=tv,"
        L"setparams=color_primaries=bt709:color_trc=bt709:"
        L"colorspace=bt709:range=tv";

    const std::wstring opaque = VideoFilterChain(true, false, false);
    Expect(opaque == L"vflip," + kScale, "bottom-up opaque chain", opaque);

    const std::wstring topDown = VideoFilterChain(false, false, false);
    Expect(topDown == kScale, "top-down opaque chain", topDown);

    const std::wstring qsvChain = VideoFilterChain(true, false, true);
    Expect(qsvChain == L"vflip," + kScale +
                        L",format=nv12,hwupload=extra_hw_frames=64",
           "QSV chain keeps the upload last", qsvChain);
    // The upload must stay last or QSV gets software frames.
    Expect(qsvChain.rfind(L"hwupload", std::wstring::npos) != std::wstring::npos &&
           qsvChain.find(L"hwupload") > qsvChain.find(L"scale="),
           "QSV upload after the conversion", qsvChain);

    // Lossless codecs keep RGB: forcing a YUV matrix here would create the
    // conversion the user explicitly avoided by picking a lossless codec.
    const std::wstring lossless = VideoFilterChain(true, true, false);
    Expect(lossless == L"vflip", "lossless keeps RGB", lossless);
    Expect(VideoFilterChain(false, true, false).empty(),
           "lossless top-down needs no filter", VideoFilterChain(false, true, false));
    Expect(lossless.find(L"scale=") == std::wstring::npos,
           "lossless must not convert", lossless);

    // A second -vf would silently replace the first and drop the flip.
    Expect(CountOf(opaque, L"vflip") == 1, "flip appears once", opaque);
    Expect(CountOf(opaque, L"scale=") == 1, "scale appears once", opaque);

    // The matrix inside the chain is the one that actually converts; the
    // setparams stamp is the one that reaches the bitstream.
    Expect(opaque.find(L"out_color_matrix=bt709") != std::wstring::npos,
           "conversion matrix is BT.709", opaque);
    Expect(opaque.find(L"out_range=tv") != std::wstring::npos,
           "conversion range is limited", opaque);
    Expect(opaque.find(L"setparams=") != std::wstring::npos,
           "colour properties are stamped on frames", opaque);
    for (const wchar_t* field : {L"color_primaries=bt709", L"color_trc=bt709",
                                 L"colorspace=bt709", L"range=tv"}) {
        Expect(opaque.find(field) != std::wstring::npos,
               "setparams field present", field);
    }

    // --- colour signalling -------------------------------------------------
    const std::wstring colour = ColorArgs();
    Expect(colour.find(L"-colorspace bt709") != std::wstring::npos,
           "matrix tagged", colour);
    Expect(colour.find(L"-color_primaries bt709") != std::wstring::npos,
           "primaries tagged", colour);
    Expect(colour.find(L"-color_trc bt709") != std::wstring::npos,
           "transfer tagged", colour);
    Expect(colour.find(L"-color_range tv") != std::wstring::npos,
           "range tagged", colour);
    // -colorspace alone only labels the stream; the conversion matrix lives in
    // the scale filter, so both must be present for the fix to be real.
    Expect(colour.find(L"out_color_matrix") == std::wstring::npos,
           "matrix belongs to the filter chain", colour);

    if (g_failures == 0) {
        std::printf("PASS output colour and tee arguments\n");
        return 0;
    }
    std::printf("%d check(s) failed\n", g_failures);
    return 1;
}
