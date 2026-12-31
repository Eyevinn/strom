use super::gl_to_va::{gl_to_va_dmabuf_pref_caps, VaBridge};
use super::*;
use gstreamer::prelude::*;
use std::str::FromStr;

fn caps(s: &str) -> gst::Caps {
    // Caps parsing needs the type system registered.
    let _ = gst::init();
    gst::Caps::from_str(s).expect("valid caps")
}

fn all(_: &str) -> bool {
    true
}

fn none(_: &str) -> bool {
    false
}

const CUDA: &str = "video/x-raw(memory:CUDAMemory), format=NV12, width=1920, height=1080";

/// D3D memory and the download out of it: what `d3d12h264dec` and
/// `d3d11h264dec` decode to on Windows.
const D3D: [(&str, Adapter, &str); 2] = [
    (
        "video/x-raw(memory:D3D12Memory), format=NV12, width=1920, height=1080",
        Adapter::D3d12Download,
        D3D12_DOWNLOAD_FACTORY,
    ),
    (
        "video/x-raw(memory:D3D11Memory), format=NV12, width=1920, height=1080",
        Adapter::D3d11Download,
        D3D11_DOWNLOAD_FACTORY,
    ),
];

const OTHER_GPU_MEMORY: [&str; 4] = [
    "memory:CUDAMemory",
    "memory:NVMM",
    "memory:VAMemory",
    "memory:DMABuf",
];

const NOT_RAW_VIDEO: [&str; 7] = [
    "video/x-h264, stream-format=avc, alignment=au",
    "video/x-h265",
    "video/x-vp9",
    "video/x-av1",
    "audio/x-raw, rate=48000",
    "ANY",
    "EMPTY",
];

// --- Consumer::GlUpload ---------------------------------------------

/// Stands in for `glupload`'s system-memory formats, which differ between
/// GStreamer versions.
fn uploads() -> gst::Caps {
    caps("video/x-raw, format=(string){ RGBA, BGRA, NV12, I420 }")
}

/// ProRes 4444 decodes to 10- or 16-bit 4:4:4 with alpha (`A444_10LE`
/// from `avdec_prores`, `AYUV64` from VideoToolbox in system memory),
/// which `glupload` does not upload: a converter goes in front.
#[test]
fn gl_upload_a_format_it_cannot_upload_gets_videoconvert() {
    for c in [
        "video/x-raw, format=AYUV64, width=1920, height=1080",
        "video/x-raw(memory:SystemMemory), format=A444_10LE, width=320, height=180",
        "video/x-raw(memory:SystemMemory, meta:GstVideoOverlayComposition), format=AYUV64",
    ] {
        assert_eq!(
            decide(&caps(c), Consumer::GlUpload(&uploads()), none),
            Ok(vec![Adapter::VideoConvert]),
            "{c}"
        );
    }
}

/// A query that offers several formats, one of which uploads, settles on
/// that one; a format in GPU memory is not converted on the CPU.
#[test]
fn gl_upload_an_offer_with_an_uploadable_format_needs_nothing() {
    for c in [
        "video/x-raw, format={ AYUV64, RGBA }",
        "video/x-raw, format=AYUV64; video/x-raw, format=NV12",
        "video/x-raw(memory:SystemMemory, meta:GstVideoOverlayComposition), format=NV12",
        "video/x-raw(memory:GLMemory), format=AYUV64",
        "video/x-raw, format=AYUV64; video/x-raw(memory:GLMemory), format=RGBA",
    ] {
        assert_eq!(
            decide(&caps(c), Consumer::GlUpload(&uploads()), none),
            Ok(vec![]),
            "{c}"
        );
    }
}

/// The real `glupload` takes the common 8-bit formats and not `AYUV64`.
#[test]
fn gl_upload_system_caps_come_from_the_registry() {
    let _ = gst::init();
    let Some(uploads) = gl_upload_system_caps() else {
        return;
    };
    assert!(caps("video/x-raw, format=RGBA").can_intersect(uploads));
    assert!(!caps("video/x-raw, format=AYUV64").can_intersect(uploads));
}

#[test]
fn gl_upload_cuda_memory_gets_cudadownload() {
    assert_eq!(
        decide(&caps(CUDA), Consumer::GlUpload(&uploads()), all),
        Ok(vec![Adapter::CudaDownload])
    );
}

#[test]
fn gl_upload_cuda_memory_without_cudadownload_is_missing() {
    assert_eq!(
        decide(&caps(CUDA), Consumer::GlUpload(&uploads()), none),
        Err(Refusal::MissingFactory {
            factory: CUDA_DOWNLOAD_FACTORY
        })
    );
}

/// `glupload` passes GL memory through and uploads system memory itself.
#[test]
fn gl_upload_takes_gl_and_system_memory_as_they_are() {
    for c in [
        "video/x-raw(memory:GLMemory), format=RGBA, width=1920, height=1080",
        "video/x-raw, format=NV12, width=1920, height=1080",
        "video/x-raw(memory:SystemMemory), format=NV12",
        "video/x-raw(memory:DMABuf), format=DMA_DRM",
        "video/x-raw(ANY)",
    ] {
        assert_eq!(
            decide(&caps(c), Consumer::GlUpload(&uploads()), all),
            Ok(vec![]),
            "{c}"
        );
        assert_eq!(
            decide(&caps(c), Consumer::GlUpload(&uploads()), none),
            Ok(vec![]),
            "{c}"
        );
    }
}

/// A producer that offers CUDA alongside something `glupload` takes — a
/// decoder's template — settles on the latter during negotiation.
#[test]
fn gl_upload_cuda_among_other_memory_types_needs_nothing() {
    let offer = caps(&format!(
        "{}; video/x-raw(memory:GLMemory), format=NV12; video/x-raw, format=NV12",
        CUDA
    ));
    assert_eq!(
        decide(&offer, Consumer::GlUpload(&uploads()), all),
        Ok(vec![])
    );
    assert_eq!(
        decide(&offer, Consumer::GlUpload(&uploads()), none),
        Ok(vec![])
    );
}

/// Extra features next to CUDA memory (an overlay meta) do not change what
/// the frames live in.
#[test]
fn gl_upload_cuda_memory_with_a_meta_feature_gets_cudadownload() {
    let c = caps("video/x-raw(memory:CUDAMemory, meta:GstVideoOverlayComposition), format=NV12");
    assert_eq!(
        decide(&c, Consumer::GlUpload(&uploads()), all),
        Ok(vec![Adapter::CudaDownload])
    );
}

/// A hardware decoder on Windows leaves its frames in D3D memory, which
/// `glupload` does not take: the GPU Vision Mixer's input never
/// negotiated with a Media Player playing H.264.
#[test]
fn gl_upload_d3d_memory_gets_its_download() {
    for (c, download, _) in D3D {
        assert_eq!(
            decide(&caps(c), Consumer::GlUpload(&uploads()), all),
            Ok(vec![download]),
            "{c}"
        );
    }
    let with_meta =
        caps("video/x-raw(memory:D3D12Memory, meta:GstVideoOverlayComposition), format=NV12");
    assert_eq!(
        decide(&with_meta, Consumer::GlUpload(&uploads()), all),
        Ok(vec![Adapter::D3d12Download])
    );
}

#[test]
fn gl_upload_d3d_memory_without_its_download_is_missing() {
    for (c, _, factory) in D3D {
        assert_eq!(
            decide(&caps(c), Consumer::GlUpload(&uploads()), none),
            Err(Refusal::MissingFactory { factory }),
            "{c}"
        );
    }
}

/// A decoder's template offers D3D memory next to system memory, and
/// settles on system memory with `glupload`.
#[test]
fn gl_upload_d3d_among_system_memory_needs_nothing() {
    let offer = caps("video/x-raw(memory:D3D12Memory), format=NV12; video/x-raw, format=NV12");
    assert_eq!(
        decide(&offer, Consumer::GlUpload(&uploads()), none),
        Ok(vec![])
    );
}

#[test]
fn gl_upload_not_raw_video_needs_nothing() {
    for c in NOT_RAW_VIDEO {
        assert_eq!(
            decide(&caps(c), Consumer::GlUpload(&uploads()), none),
            Ok(vec![]),
            "{c}"
        );
    }
}

// --- Consumer::Accepts ----------------------------------------------

const SYSTEM_CONSUMER: &str = "video/x-raw, format=(string){ NV12, I420 }";

#[test]
fn accepts_gl_only_producer_into_system_consumer_is_downloaded() {
    let consumer = caps(SYSTEM_CONSUMER);
    assert_eq!(
        decide(
            &caps("video/x-raw(memory:GLMemory), format=RGBA, width=1280, height=720"),
            Consumer::Accepts(&consumer),
            none
        ),
        Ok(vec![Adapter::GlDownload])
    );
}

/// It would have linked on its own, so the download is not what is missing.
#[test]
fn accepts_producer_that_also_offers_system_memory_needs_nothing() {
    let consumer = caps(SYSTEM_CONSUMER);
    assert_eq!(
        decide(
            &caps("video/x-raw(memory:GLMemory), format=RGBA; video/x-raw, format=NV12"),
            Consumer::Accepts(&consumer),
            none
        ),
        Ok(vec![])
    );
}

/// A `gldownload` produces system memory, so a consumer that takes only GPU
/// memory, of whatever kind, or no raw video, cannot be fed by one.
#[test]
fn accepts_gpu_only_or_non_raw_consumer_needs_nothing() {
    let producer = caps("video/x-raw(memory:GLMemory), format=RGBA");
    for c in [
        "video/x-raw(memory:GLMemory), format=NV12",
        "video/x-raw(memory:CUDAMemory), format=NV12",
        "video/x-raw(memory:NVMM), format=NV12",
        "video/x-raw(memory:D3D11Memory), format=NV12",
        "video/x-raw(memory:VAMemory), format=NV12",
        "video/x-h264",
        "EMPTY",
    ] {
        let consumer = caps(c);
        assert_eq!(
            decide(&producer, Consumer::Accepts(&consumer), none),
            Ok(vec![]),
            "{c}"
        );
    }
}

#[test]
fn accepts_any_consumer_and_raw_any_consumer_take_a_download() {
    let producer = caps("video/x-raw(memory:GLMemory), format=RGBA");
    for c in ["ANY", "video/x-raw(ANY)"] {
        let consumer = caps(c);
        assert_eq!(
            decide(&producer, Consumer::Accepts(&consumer), none),
            Ok(vec![Adapter::GlDownload]),
            "{c}"
        );
    }
}

#[test]
fn accepts_other_gpu_memory_and_non_raw_producers_need_nothing() {
    let consumer = caps("ANY");
    for feature in OTHER_GPU_MEMORY {
        let c = caps(&format!("video/x-raw({}), format=NV12", feature));
        assert_eq!(
            decide(&c, Consumer::Accepts(&consumer), none),
            Ok(vec![]),
            "{feature}"
        );
    }
    for c in NOT_RAW_VIDEO.iter().chain(&["video/x-raw(ANY)"]) {
        assert_eq!(
            decide(&caps(c), Consumer::Accepts(&consumer), none),
            Ok(vec![]),
            "{c}"
        );
    }
}

/// WHEP Output's corrected caps take system memory only, so D3D memory is
/// downloaded rather than handed to a sink that cannot encode it.
#[test]
fn accepts_d3d_memory_into_a_system_consumer_is_downloaded() {
    for consumer in ["video/x-raw", SYSTEM_CONSUMER] {
        let consumer = caps(consumer);
        for (c, download, factory) in D3D {
            assert_eq!(
                decide(&caps(c), Consumer::Accepts(&consumer), all),
                Ok(vec![download]),
                "{c}"
            );
            assert_eq!(
                decide(&caps(c), Consumer::Accepts(&consumer), none),
                Err(Refusal::MissingFactory { factory }),
                "{c}"
            );
        }
    }
}

/// A consumer that lists D3D memory takes it as it is.
#[test]
fn accepts_d3d_memory_into_a_consumer_that_lists_it_needs_nothing() {
    for consumer in [
        "video/x-raw(memory:D3D12Memory); video/x-raw(memory:D3D11Memory); video/x-raw",
        "ANY",
        "video/x-raw(ANY)",
    ] {
        let consumer = caps(consumer);
        for (c, _, _) in D3D {
            assert_eq!(
                decide(&caps(c), Consumer::Accepts(&consumer), all),
                Ok(vec![]),
                "{c} into {consumer}"
            );
        }
    }
}

/// What a sink that takes system memory only (WHEP Output's corrected
/// caps) gets for each producer: a download for GL memory, nothing for
/// the memory types its encoders may take.
#[test]
fn accepts_plain_raw_video_consumer() {
    let consumer = caps("video/x-raw");
    for (producer, expected) in [
        (
            "video/x-raw(memory:GLMemory), format=NV12, width=1280, height=720",
            vec![Adapter::GlDownload],
        ),
        (
            "video/x-raw(memory:GLMemory), format=RGBA, width=1920, height=1080",
            vec![Adapter::GlDownload],
        ),
        ("video/x-raw, format=NV12, width=1280, height=720", vec![]),
        ("video/x-raw(memory:SystemMemory), format=RGBA", vec![]),
    ] {
        assert_eq!(
            decide(&caps(producer), Consumer::Accepts(&consumer), none),
            Ok(expected),
            "{producer}"
        );
    }
    for feature in OTHER_GPU_MEMORY {
        let c = caps(&format!("video/x-raw({}), format=NV12", feature));
        assert_eq!(
            decide(&c, Consumer::Accepts(&consumer), none),
            Ok(vec![]),
            "{feature}"
        );
    }
    for c in NOT_RAW_VIDEO {
        assert_eq!(
            decide(&caps(c), Consumer::Accepts(&consumer), none),
            Ok(vec![]),
            "{c}"
        );
    }
}

// --- Consumer::OtherPipeline ---------------------------------------

/// GL memory from another flow's context is downloaded, and pinned to
/// system memory. Without `gldownload` it is refused, naming it.
#[test]
fn other_pipeline_gl_memory_gets_gldownload() {
    let gl = caps("video/x-raw(memory:GLMemory), format=RGBA, width=1280, height=720");
    assert_eq!(
        decide(&gl, Consumer::OtherPipeline, all),
        Ok(vec![Adapter::GlDownload, Adapter::SystemMemoryPin])
    );
    assert_eq!(
        decide(&gl, Consumer::OtherPipeline, none),
        Err(Refusal::MissingFactory {
            factory: GL_DOWNLOAD_FACTORY
        })
    );
}

/// Only GL needs the other pipeline's context. CUDA and D3D memory cross
/// as they are, and so does everything that is not GPU memory.
#[test]
fn other_pipeline_passes_everything_but_gl_memory() {
    let mut passing = vec![
        CUDA,
        "video/x-raw, format=NV12, width=1920, height=1080",
        "video/x-raw(memory:GLMemory), format=RGBA; video/x-raw, format=RGBA",
        "video/x-h264, stream-format=byte-stream",
        "audio/x-raw, format=F32LE, rate=48000, channels=2",
        "ANY",
        "EMPTY",
    ];
    passing.extend(D3D.iter().map(|(c, _, _)| *c));
    for c in passing {
        assert_eq!(
            decide(&caps(c), Consumer::OtherPipeline, none),
            Ok(vec![]),
            "{c}"
        );
    }
}

// --- Consumer::SystemMemory ----------------------------------------

#[test]
fn system_memory_takes_system_memory_as_it_is() {
    for c in [
        "video/x-raw, format=NV12, width=1920, height=1080",
        "video/x-raw(memory:SystemMemory), format=RGBA",
        "video/x-raw(meta:GstVideoOverlayComposition), format=RGBA",
        "video/x-raw(ANY)",
    ] {
        assert_eq!(
            decide(&caps(c), Consumer::SystemMemory, none),
            Ok(vec![]),
            "{c}"
        );
    }
}

#[test]
fn system_memory_gl_memory_gets_gldownload() {
    assert_eq!(
        decide(
            &caps("video/x-raw(memory:GLMemory), format=RGBA, width=1280, height=720"),
            Consumer::SystemMemory,
            none
        ),
        Ok(vec![Adapter::GlDownload])
    );
}

/// The thumbnail tap's defect: CUDA memory on its tee went to a CPU
/// converter that refuses it.
#[test]
fn system_memory_cuda_memory_gets_cudadownload() {
    assert_eq!(
        decide(&caps(CUDA), Consumer::SystemMemory, all),
        Ok(vec![Adapter::CudaDownload])
    );
    assert_eq!(
        decide(
            &caps("video/x-raw(memory:CUDAMemory, meta:GstVideoOverlayComposition), format=NV12"),
            Consumer::SystemMemory,
            all
        ),
        Ok(vec![Adapter::CudaDownload])
    );
}

#[test]
fn system_memory_d3d_memory_gets_its_download() {
    for (c, download, factory) in D3D {
        assert_eq!(
            decide(&caps(c), Consumer::SystemMemory, all),
            Ok(vec![download]),
            "{c}"
        );
        assert_eq!(
            decide(&caps(c), Consumer::SystemMemory, none),
            Err(Refusal::MissingFactory { factory }),
            "{c}"
        );
    }
}

#[test]
fn system_memory_cuda_memory_without_cudadownload_is_missing() {
    assert_eq!(
        decide(&caps(CUDA), Consumer::SystemMemory, none),
        Err(Refusal::MissingFactory {
            factory: CUDA_DOWNLOAD_FACTORY
        })
    );
}

/// Memory nothing here downloads is refused, naming the feature, instead
/// of being handed to a converter that would fail to negotiate.
#[test]
fn system_memory_other_gpu_memory_is_refused() {
    for feature in ["memory:NVMM", "memory:VAMemory"] {
        assert_eq!(
            decide(
                &caps(&format!("video/x-raw({}), format=NV12", feature)),
                Consumer::SystemMemory,
                all
            ),
            Err(Refusal::UnsupportedMemory {
                feature: feature.to_string()
            }),
            "{feature}"
        );
    }
}

#[test]
fn system_memory_gpu_memory_alongside_system_memory_needs_nothing() {
    let offer = caps("video/x-raw(memory:NVMM), format=NV12; video/x-raw, format=NV12");
    assert_eq!(decide(&offer, Consumer::SystemMemory, none), Ok(vec![]));
}

/// A tap behind an encoder reads raw frames it will never get: refused,
/// naming what arrived.
#[test]
fn system_memory_not_raw_video_is_refused() {
    for (c, media) in [
        (
            "video/x-h264, stream-format=avc, alignment=au",
            "video/x-h264",
        ),
        ("video/x-h265", "video/x-h265"),
        ("audio/x-raw, rate=48000", "audio/x-raw"),
    ] {
        assert_eq!(
            decide(&caps(c), Consumer::SystemMemory, all),
            Err(Refusal::NotRawVideo {
                media: media.to_string()
            }),
            "{c}"
        );
    }
}

#[test]
fn system_memory_any_and_empty_need_nothing() {
    for c in ["ANY", "EMPTY"] {
        assert_eq!(
            decide(&caps(c), Consumer::SystemMemory, none),
            Ok(vec![]),
            "{c}"
        );
    }
}

// --- Consumer::Exactly ----------------------------------------------

/// What `videoconvert` in front of `x264enc` answers: system memory, any
/// format.
const SOFTWARE_ENCODER: &str = "video/x-raw, width=[1, 32767], height=[1, 32767]";

/// What `videoconvert` in front of `nvh264enc` answers: CUDA and GL memory
/// in the formats the encoder takes, system memory in any.
const NVENC: &str = "video/x-raw(memory:CUDAMemory), format={ NV12, Y444, RGBA, BGRA }; \
     video/x-raw(memory:GLMemory), format={ NV12, Y444, RGBA, BGRA }; \
     video/x-raw";

/// The defect in #1104: `nvh264dec` decodes to CUDA memory, and an encoder
/// that lists CUDA memory takes it with no download and no converter.
#[test]
fn exactly_memory_the_consumer_lists_passes_as_it_is() {
    let consumer = caps(NVENC);
    for c in [
        CUDA,
        "video/x-raw(memory:GLMemory), format=RGBA, width=1280, height=720",
        "video/x-raw, format=NV12, width=1280, height=720",
        "video/x-raw, format=P010_10LE, width=1280, height=720",
    ] {
        assert_eq!(
            decide(&caps(c), Consumer::Exactly(&consumer), none),
            Ok(vec![]),
            "{c}"
        );
    }
}

/// A software encoder takes system memory only: every GPU memory a
/// download exists for is downloaded.
#[test]
fn exactly_memory_the_consumer_leaves_out_is_downloaded() {
    let consumer = caps(SOFTWARE_ENCODER);
    let mut cases = vec![
        (
            "video/x-raw(memory:GLMemory), format=RGBA, width=1280, height=720",
            Adapter::GlDownload,
            GL_DOWNLOAD_FACTORY,
        ),
        (CUDA, Adapter::CudaDownload, CUDA_DOWNLOAD_FACTORY),
        (
            "video/x-raw(memory:CUDAMemory, meta:GstVideoOverlayComposition), format=NV12",
            Adapter::CudaDownload,
            CUDA_DOWNLOAD_FACTORY,
        ),
    ];
    cases.extend(D3D);
    for (c, download, factory) in cases {
        assert_eq!(
            decide_with(
                &caps(c),
                Consumer::Exactly(&consumer),
                all,
                &cuda_download_template_unknown
            ),
            Ok(vec![download, Adapter::SystemMemoryPin]),
            "{c}"
        );
        assert_eq!(
            decide(&caps(c), Consumer::Exactly(&consumer), none),
            Err(Refusal::MissingFactory { factory }),
            "{c}"
        );
    }
}

/// CUDA memory in a format the encoder does not take in CUDA memory is
/// downloaded, so the converter can change its format on the CPU.
#[test]
fn exactly_gpu_memory_in_a_format_the_consumer_does_not_list_is_downloaded() {
    let consumer = caps(NVENC);
    assert_eq!(
        decide(
            &caps("video/x-raw(memory:CUDAMemory), format=P010_10LE"),
            Consumer::Exactly(&consumer),
            all
        ),
        Ok(vec![Adapter::CudaDownload, Adapter::SystemMemoryPin])
    );
}

/// `cudadownload` as on a host without it, where its template is unknown and
/// a download counts as taking everything; every other adapter's template as
/// installed. Keeps a test of `cudadownload` the same on a host with the real
/// element, whose template lists CUDA memory without meta features (#1166).
fn cuda_download_template_unknown(adapter: Adapter) -> Option<gst::Caps> {
    (adapter != Adapter::CudaDownload)
        .then(|| adapter.sink_template().cloned())
        .flatten()
}

/// The real `cudadownload` lists CUDA memory with no meta feature, so CUDA
/// memory that carries an overlay meta is refused with a reason, not a yes
/// that fails not-negotiated once the CAPS event arrives (#1166).
#[test]
fn a_cuda_download_that_does_not_take_the_meta_feature_is_refused() {
    let encoder = caps(SOFTWARE_ENCODER);
    let with_meta =
        caps("video/x-raw(memory:CUDAMemory, meta:GstVideoOverlayComposition), format=NV12");
    assert_eq!(
        decide_with(
            &with_meta,
            Consumer::Exactly(&encoder),
            all,
            &nv12_only_cudadownload
        ),
        Err(Refusal::NotDownloadable {
            download: Adapter::CudaDownload,
        })
    );
}

/// A `cudadownload` that takes NV12 only: a download whose element does
/// not list every pixel format.
fn nv12_only_cudadownload(adapter: Adapter) -> Option<gst::Caps> {
    (adapter == Adapter::CudaDownload).then(|| caps("video/x-raw(memory:CUDAMemory), format=NV12"))
}

/// A download whose element does not take the pixel format is refused,
/// not a yes that fails not-negotiated once the CAPS event arrives: for an
/// encoder's input, and for a scaler that is not installed.
#[test]
fn a_download_that_does_not_take_the_pixel_format_is_refused() {
    let p010 = caps("video/x-raw(memory:CUDAMemory), format=P010_10LE, width=320, height=240");
    let refused = Err(Refusal::NotDownloadable {
        download: Adapter::CudaDownload,
    });
    let encoder = caps(SOFTWARE_ENCODER);
    assert_eq!(
        decide_with(
            &p010,
            Consumer::Exactly(&encoder),
            all,
            &nv12_only_cudadownload
        ),
        refused
    );
    let output = caps("video/x-raw, width=160, height=120");
    assert_eq!(
        decide_with(
            &p010,
            Consumer::ScaleConvert(&output),
            all,
            &nv12_only_cudadownload
        ),
        refused
    );
    // The format it does take is downloaded.
    assert_eq!(
        decide_with(
            &caps(CUDA),
            Consumer::Exactly(&encoder),
            all,
            &nv12_only_cudadownload
        ),
        Ok(vec![Adapter::CudaDownload, Adapter::SystemMemoryPin])
    );
}

/// Inter Input's input: GL memory in a pixel format `gldownload` does not
/// take is refused, not linked into a bare not-negotiated.
#[test]
fn other_pipeline_gl_memory_gldownload_does_not_take_is_refused() {
    let rgba_only = |adapter: Adapter| {
        (adapter == Adapter::GlDownload).then(|| caps("video/x-raw(memory:GLMemory), format=RGBA"))
    };
    let nv12 = caps("video/x-raw(memory:GLMemory), format=NV12, width=320, height=240");
    assert_eq!(
        decide_with(&nv12, Consumer::OtherPipeline, all, &rgba_only),
        Err(Refusal::NotDownloadable {
            download: Adapter::GlDownload
        })
    );
}

/// `sink_template` caches one slot per entry of `ALL`, and an adapter
/// left out has no template. The match fails to compile when a variant is
/// added, as a reminder to list it; the count catches one listed twice.
#[test]
fn every_adapter_is_listed_in_all() {
    for adapter in Adapter::ALL {
        assert_eq!(
            Adapter::ALL.iter().filter(|a| **a == adapter).count(),
            1,
            "{adapter:?}"
        );
        match adapter {
            Adapter::GlDownload
            | Adapter::CudaDownload
            | Adapter::D3d12Download
            | Adapter::D3d11Download
            | Adapter::VideoConvert
            | Adapter::VideoScale
            | Adapter::GlScale
            | Adapter::CudaScale
            | Adapter::D3d12Scale
            | Adapter::D3d11Scale
            | Adapter::GlToNv12
            | Adapter::GlTo2d
            | Adapter::GlTo2dNv12
            | Adapter::GlToVa
            | Adapter::GlUpload
            | Adapter::SystemMemoryPin => {}
        }
    }
}

/// Windows: `nvh264enc` takes D3D12 memory but not D3D11.
#[test]
fn exactly_d3d_memory_follows_the_consumer_list() {
    let consumer = caps("video/x-raw(memory:D3D12Memory), format=NV12; video/x-raw");
    assert_eq!(
        decide(&caps(D3D[0].0), Consumer::Exactly(&consumer), none),
        Ok(vec![])
    );
    assert_eq!(
        decide(&caps(D3D[1].0), Consumer::Exactly(&consumer), all),
        Ok(vec![Adapter::D3d11Download, Adapter::SystemMemoryPin])
    );
}

#[test]
fn exactly_memory_nothing_downloads_is_refused() {
    let consumer = caps(SOFTWARE_ENCODER);
    for feature in ["memory:NVMM", "memory:VAMemory", "memory:DMABuf"] {
        assert_eq!(
            decide(
                &caps(&format!("video/x-raw({}), format=NV12", feature)),
                Consumer::Exactly(&consumer),
                all
            ),
            Err(Refusal::UnsupportedMemory {
                feature: feature.to_string()
            }),
            "{feature}"
        );
    }
}

/// A consumer that takes no system memory cannot be fed by a download.
#[test]
fn exactly_a_consumer_without_system_memory_gets_no_download() {
    let consumer = caps("video/x-raw(memory:VAMemory), format=NV12");
    assert_eq!(
        decide(&caps(CUDA), Consumer::Exactly(&consumer), all),
        Err(Refusal::UnsupportedMemory {
            feature: CUDA_MEMORY_FEATURE.to_string()
        })
    );
}

#[test]
fn exactly_encoded_video_the_consumer_leaves_out_is_refused() {
    let consumer = caps(SOFTWARE_ENCODER);
    assert_eq!(
        decide(
            &caps("video/x-h264, stream-format=avc, alignment=au"),
            Consumer::Exactly(&consumer),
            all
        ),
        Err(Refusal::NotRawVideo {
            media: "video/x-h264".to_string()
        })
    );
}

#[test]
fn exactly_any_empty_and_unconstrained_need_nothing() {
    let consumer = caps(SOFTWARE_ENCODER);
    for c in ["ANY", "EMPTY", "video/x-raw(ANY)"] {
        assert_eq!(
            decide(&caps(c), Consumer::Exactly(&consumer), none),
            Ok(vec![]),
            "{c}"
        );
    }
    let any = caps("ANY");
    assert_eq!(
        decide(&caps(CUDA), Consumer::Exactly(&any), none),
        Ok(vec![])
    );
}

#[test]
fn every_download_names_its_memory_and_plugin() {
    for download in Adapter::DOWNLOADS {
        assert!(download.memory_feature().is_some(), "{download:?}");
        assert_eq!(Adapter::download_from(download.factory()), Some(download));
    }
    assert_eq!(Adapter::download_from(VIDEO_CONVERT_FACTORY), None);
    assert_eq!(Adapter::CudaDownload.plugin(), "nvcodec");
}

#[test]
fn build_elements_names_the_download_after_the_prefix() {
    let _ = gst::init();
    let elements = build_elements(&[Adapter::GlDownload], "in").expect("elements");
    let names: Vec<String> = elements.iter().map(|e| e.name().to_string()).collect();
    assert_eq!(names, ["in_gldownload"]);
    assert_eq!(
        elements[0]
            .factory()
            .map(|f| f.name().to_string())
            .as_deref(),
        Some("gldownload")
    );
}

#[test]
fn every_adapter_is_made_from_its_factory() {
    for adapter in [
        Adapter::GlDownload,
        Adapter::CudaDownload,
        Adapter::D3d12Download,
        Adapter::D3d11Download,
        Adapter::VideoConvert,
    ] {
        assert_eq!(
            adapter.downloads_device_memory(),
            matches!(
                adapter.factory(),
                CUDA_DOWNLOAD_FACTORY | D3D12_DOWNLOAD_FACTORY | D3D11_DOWNLOAD_FACTORY
            ),
            "{adapter:?}"
        );
    }
    assert_eq!(Adapter::D3d12Download.factory(), "d3d12download");
    assert_eq!(Adapter::D3d11Download.factory(), "d3d11download");
}

/// For a consumer that ends in 8-bit 4:2:0, 8-bit RGB in GL memory is made
/// NV12 before its download; nothing else changes.
#[test]
fn only_even_8bit_rgb_is_converted_before_a_gl_download() {
    let _ = gst::init();
    let (major, minor, _, _) = gst::version();
    if !factory_available(GL_CONVERT_FACTORY)
        || !factory_available(GL_DOWNLOAD_FACTORY)
        || !gl_rgb_to_yuv_is_correct(major, minor)
    {
        return;
    }
    let encoder = caps(SOFTWARE_ENCODER);
    let gl = |format: &str, width: i32| {
        caps(&format!(
            "video/x-raw(memory:GLMemory), format={format}, width={width}, height=720"
        ))
    };
    let pinned = Ok(vec![Adapter::GlDownload, Adapter::SystemMemoryPin]);
    let subsampled = |producer: &gst::Caps, consumer: &gst::Caps| {
        decide(
            producer,
            Consumer::ExactlySubsampled(consumer),
            factory_available,
        )
    };
    for format in ["RGBA", "BGRA", "RGBx"] {
        assert_eq!(
            subsampled(&gl(format, 1280), &encoder),
            Ok(vec![
                Adapter::GlToNv12,
                Adapter::GlDownload,
                Adapter::SystemMemoryPin
            ]),
            "{format}"
        );
        assert_eq!(
            decide(
                &gl(format, 1280),
                Consumer::Exactly(&encoder),
                factory_available
            ),
            pinned,
            "{format}: a consumer that may keep full chroma"
        );
    }
    for format in ["NV12", "I420", "Y444", "RGBA64_LE", "RGB10A2_LE"] {
        assert_eq!(subsampled(&gl(format, 1280), &encoder), pinned, "{format}");
    }
    assert_eq!(
        subsampled(&gl("RGBA", 1281), &encoder),
        pinned,
        "an odd width"
    );
    let lists_gl = caps("video/x-raw(memory:GLMemory); video/x-raw");
    assert_eq!(
        subsampled(&gl("RGBA", 1280), &lists_gl),
        Ok(vec![]),
        "an encoder that takes GL memory"
    );
}

#[test]
fn gl_conversion_needs_gstreamer_1_24() {
    assert!(!gl_rgb_to_yuv_is_correct(1, 22));
    assert!(gl_rgb_to_yuv_is_correct(1, 24));
    assert!(gl_rgb_to_yuv_is_correct(1, 28));
}

// --- Adapter::GlToVa ------------------------------------------------

/// A GPU Vision Mixer's output.
const MIXER: &str = "video/x-raw(memory:GLMemory), format=RGBA, width=1280, height=720, \
     texture-target=2D";

/// What `videoconvert` in front of `qsvh264enc` or `vah264enc` answers.
const VA_ENCODER: &str = "video/x-raw(memory:VAMemory), format=NV12; video/x-raw";

/// Stands in for `glshader`'s sink template; every other template is unknown.
fn glshader_only(adapter: Adapter) -> Option<gst::Caps> {
    (adapter == Adapter::GlToVa)
        .then(|| caps("video/x-raw(memory:GLMemory), format=RGBA, texture-target=2D"))
}

/// Stands in for `vapostproc`'s pad templates.
fn vapostproc(direction: gst::PadDirection) -> Option<gst::Caps> {
    Some(match direction {
        gst::PadDirection::Sink => caps(
            "video/x-raw(memory:VAMemory), format=NV12; \
             video/x-raw(memory:DMABuf), format=DMA_DRM, \
             drm-format=(string){ NV12:0x0100000000000009, AR30:0x0100000000000009, \
             AB24:0x0100000000000009, AB24 }; \
             video/x-raw, format=RGBA",
        ),
        _ => caps("video/x-raw(memory:VAMemory), format={ NV12, RGBA }; video/x-raw"),
    })
}

fn no_vapostproc(_: gst::PadDirection) -> Option<gst::Caps> {
    None
}

fn bridge(enabled: bool) -> VaBridge {
    VaBridge {
        enabled,
        gst_version: (1, 24),
        vapostproc,
    }
}

/// The decision with stand-ins, for both kinds of encoder consumer, which must
/// agree wherever the bridge is concerned.
fn bridged(
    producer: &str,
    takes: &str,
    missing: &str,
    bridge: &VaBridge,
) -> [Result<Vec<Adapter>, Refusal>; 2] {
    let producer = caps(producer);
    let takes = caps(takes);
    [
        Consumer::Exactly(&takes),
        Consumer::ExactlySubsampled(&takes),
    ]
    .map(|consumer| {
        decide_with_gl_to_va(
            &producer,
            consumer,
            |f: &str| f != missing,
            &glshader_only,
            bridge,
        )
    })
}

/// The decision without the bridge.
fn unbridged(producer: &str, takes: &str, missing: &str) -> [Result<Vec<Adapter>, Refusal>; 2] {
    let producer = caps(producer);
    let takes = caps(takes);
    [
        Consumer::Exactly(&takes),
        Consumer::ExactlySubsampled(&takes),
    ]
    .map(|consumer| decide_with(&producer, consumer, |f: &str| f != missing, &glshader_only))
}

#[test]
fn gl_to_va_is_picked_for_gl_rgba_into_a_va_encoder_when_on() {
    let picked = Ok(vec![Adapter::GlToVa]);
    assert_eq!(
        bridged(MIXER, VA_ENCODER, "", &bridge(true)),
        [picked.clone(), picked]
    );
}

#[test]
fn gl_to_va_off_leaves_the_gl_download() {
    let download = Ok(vec![Adapter::GlDownload, Adapter::SystemMemoryPin]);
    assert_eq!(
        bridged(MIXER, VA_ENCODER, "", &bridge(false)),
        [download.clone(), download]
    );
}

/// Everything the bridge cannot or should not do gets the answer it would get
/// with the bridge off.
#[test]
fn gl_to_va_on_changes_nothing_it_cannot_bridge() {
    let same = |producer: &str, takes: &str, missing: &str, bridge: &VaBridge| {
        assert_eq!(
            bridged(producer, takes, missing, bridge),
            unbridged(producer, takes, missing),
            "{producer} into {takes}, without '{missing}'"
        );
    };
    let on = bridge(true);
    for missing in [VA_POSTPROC_FACTORY, GL_SHADER_FACTORY, GL_DOWNLOAD_FACTORY] {
        same(MIXER, VA_ENCODER, missing, &on);
    }
    // x264enc: system memory only.
    same(MIXER, SOFTWARE_ENCODER, "", &on);
    // Encoders that take GL memory, in this format or another.
    same(
        MIXER,
        "video/x-raw(memory:GLMemory); video/x-raw(memory:VAMemory); video/x-raw",
        "",
        &on,
    );
    same(
        MIXER,
        "video/x-raw(memory:GLMemory), format=NV12; video/x-raw(memory:VAMemory); video/x-raw",
        "",
        &on,
    );
    // GL input `glshader` does not take.
    same(
        "video/x-raw(memory:GLMemory), format=NV12, width=1280, height=720, texture-target=2D",
        VA_ENCODER,
        "",
        &on,
    );
    // VA memory in a format `vapostproc` does not output.
    same(
        MIXER,
        "video/x-raw(memory:VAMemory), format=Y444; video/x-raw",
        "",
        &on,
    );
    // Not GL memory.
    same(CUDA, VA_ENCODER, "", &on);
    let old_gstreamer = VaBridge {
        gst_version: (1, 22),
        ..bridge(true)
    };
    same(MIXER, VA_ENCODER, "", &old_gstreamer);
    let not_installed = VaBridge {
        vapostproc: no_vapostproc,
        ..bridge(true)
    };
    same(MIXER, VA_ENCODER, "", &not_installed);
}

#[test]
fn gl_to_va_prefers_ab24_dmabuf_then_any_dmabuf_then_system_memory() {
    let sink = vapostproc(gst::PadDirection::Sink).expect("stand-in");
    let pref = gl_to_va_dmabuf_pref_caps(&sink);
    let expected = [
        "video/x-raw(memory:DMABuf), format=DMA_DRM, \
         drm-format=(string){ AB24:0x0100000000000009, AB24 }",
        "video/x-raw(memory:DMABuf)",
        "video/x-raw",
    ];
    let got: Vec<_> = pref.iter_with_features().collect();
    assert_eq!(got.len(), expected.len(), "{pref}");
    for (index, ((structure, features), expected)) in got.into_iter().zip(expected).enumerate() {
        let expected = caps(expected);
        let (wanted, _) = expected.iter_with_features().next().expect("one structure");
        assert_eq!(structure, wanted, "structure {index} of {pref}");
        assert_eq!(
            features.contains(DMABUF_MEMORY_FEATURE),
            index < 2,
            "memory of structure {index} of {pref}"
        );
    }
}

/// Each input's own `glshader` is in front of its `gldownload`, or two inputs
/// behind a `tee` crash (docs/UPSTREAM_NOTES.md).
#[test]
fn gl_to_va_links_glshader_ahead_of_gldownload() {
    assert_eq!(
        Adapter::GlToVa.factories(),
        [
            "glshader",
            "gldownload",
            "capsfilter",
            "vapostproc",
            "capsfilter"
        ]
    );
}

#[test]
fn gl_to_va_is_off_unless_turned_on() {
    for value in [None, Some(""), Some("  "), Some("off"), Some("disable")] {
        assert_eq!(parse_gl_to_va(value), Ok(false), "{value:?}");
    }
    for value in ["on", "enable", " ON "] {
        assert_eq!(parse_gl_to_va(Some(value)), Ok(true), "{value:?}");
    }
    for value in ["1", "true", "auto"] {
        assert_eq!(
            parse_gl_to_va(Some(value)),
            Err(value.to_string()),
            "{value:?}"
        );
    }
}

// --- DMABuf through glupload ----------------------------------------

/// What `vah264dec` decodes to on GStreamer 1.24 and later.
const DMA_DRM: &str = "video/x-raw(memory:DMABuf), format=DMA_DRM, \
     drm-format=(string)NV12:0x0100000000000009, width=1920, height=1080";

const THUMBNAIL: &str = "video/x-raw, format=RGBA, width=320, height=180";

/// Stands in for the GL elements' sink templates, `glupload`'s as on
/// GStreamer 1.24.
fn gl_1_24(adapter: Adapter) -> Option<gst::Caps> {
    match adapter {
        Adapter::GlUpload => Some(caps("video/x-raw(memory:DMABuf), format=DMA_DRM")),
        Adapter::GlScale | Adapter::GlDownload => Some(caps("video/x-raw(memory:GLMemory)")),
        _ => None,
    }
}

/// `glupload`'s DMABuf entry as before GStreamer 1.24: no `DMA_DRM`.
fn gl_1_22(adapter: Adapter) -> Option<gst::Caps> {
    match adapter {
        Adapter::GlUpload => Some(caps(
            "video/x-raw(memory:DMABuf), format=(string){ NV12, RGBA }",
        )),
        other => gl_1_24(other),
    }
}

fn scaled_dmabuf(
    output: &str,
    available: impl Fn(&str) -> bool,
    templates: SinkTemplates<'_>,
) -> Result<Vec<Adapter>, Refusal> {
    let output = caps(output);
    decide_with(
        &caps(DMA_DRM),
        Consumer::ScaleConvert(&output),
        available,
        templates,
    )
}

#[test]
fn scale_convert_dmabuf_is_uploaded_scaled_then_downloaded() {
    assert_eq!(
        scaled_dmabuf(THUMBNAIL, all, &gl_1_24),
        Ok(vec![
            Adapter::GlUpload,
            Adapter::GlScale,
            Adapter::GlDownload,
            Adapter::SystemMemoryPin,
            Adapter::VideoConvert
        ])
    );
}

#[test]
fn scale_convert_dmabuf_without_a_gl_scaler_downloads_first() {
    assert_eq!(
        scaled_dmabuf(THUMBNAIL, |f: &str| f != "glcolorscale", &gl_1_24),
        Ok(vec![
            Adapter::GlUpload,
            Adapter::GlDownload,
            Adapter::SystemMemoryPin,
            Adapter::VideoScale,
            Adapter::VideoConvert
        ])
    );
}

/// The scaler's src template is read from the registry.
#[test]
fn scale_convert_dmabuf_stays_on_the_gpu_for_a_gl_output() {
    let _ = gst::init();
    if Scaler::Gl.template(gst::PadDirection::Src).is_none() {
        return;
    }
    assert_eq!(
        scaled_dmabuf(
            "video/x-raw(memory:GLMemory), format=RGBA, width=320, height=180",
            all,
            &gl_1_24
        ),
        Ok(vec![Adapter::GlUpload, Adapter::GlScale])
    );
}

/// `gldownload` cannot map the external-oes textures `glupload` can hand out,
/// so a GL conversion goes between them (#2036).
#[test]
fn system_memory_dmabuf_is_uploaded_converted_and_downloaded() {
    let producer = caps(DMA_DRM);
    let (major, minor, _, _) = gst::version();
    let conversion = if gl_rgb_to_yuv_is_correct(major, minor) {
        Adapter::GlTo2dNv12
    } else {
        Adapter::GlTo2d
    };
    assert_eq!(
        decide_with(&producer, Consumer::SystemMemory, all, &gl_1_24),
        Ok(vec![
            Adapter::GlUpload,
            conversion,
            Adapter::GlDownload,
            Adapter::SystemMemoryPin
        ])
    );
    assert_eq!(
        decide_with(
            &producer,
            Consumer::SystemMemory,
            |f: &str| f != GL_CONVERT_FACTORY,
            &gl_1_24
        ),
        Err(Refusal::MissingFactory {
            factory: GL_CONVERT_FACTORY
        })
    );
}

/// Before GStreamer 1.24 GL converts RGB to YUV with the wrong matrix, so the
/// DMABuf conversion does not ask for NV12 there.
#[test]
fn dmabuf_conversion_makes_nv12_from_gstreamer_1_24() {
    assert_eq!(dmabuf_gl_conversion(1, 22), Adapter::GlTo2d);
    assert_eq!(dmabuf_gl_conversion(1, 24), Adapter::GlTo2dNv12);
}

#[test]
fn dmabuf_conversion_pins_2d_textures() {
    let _ = gst::init();
    if !factory_available(GL_CONVERT_FACTORY) {
        return;
    }
    let pinned = |adapter| {
        let elements = build_elements(&[adapter], "in").expect("elements");
        elements[1].property::<gst::Caps>("caps")
    };
    assert_eq!(
        pinned(Adapter::GlTo2d),
        caps("video/x-raw(memory:GLMemory), texture-target=(string)2D")
    );
    assert_eq!(
        pinned(Adapter::GlTo2dNv12),
        caps("video/x-raw(memory:GLMemory), texture-target=(string)2D, format=(string)NV12")
    );
}

#[test]
fn dmabuf_without_glupload_is_missing() {
    let missing = Err(Refusal::MissingFactory {
        factory: GL_UPLOAD_FACTORY,
    });
    assert_eq!(scaled_dmabuf(THUMBNAIL, none, &gl_1_24), missing);
    assert_eq!(
        decide_with(&caps(DMA_DRM), Consumer::SystemMemory, none, &gl_1_24),
        missing
    );
}

#[test]
fn dmabuf_glupload_does_not_take_is_refused() {
    let refused = Err(Refusal::UnsupportedMemory {
        feature: "memory:DMABuf".to_string(),
    });
    assert_eq!(scaled_dmabuf(THUMBNAIL, all, &gl_1_22), refused);
    assert_eq!(
        decide_with(&caps(DMA_DRM), Consumer::SystemMemory, all, &gl_1_22),
        refused
    );
}

#[test]
fn build_elements_puts_glupload_before_the_scaler_and_the_download() {
    let _ = gst::init();
    let adapters = [
        Adapter::GlUpload,
        Adapter::GlScale,
        Adapter::GlDownload,
        Adapter::SystemMemoryPin,
    ];
    if !adapters
        .iter()
        .flat_map(|a| a.factories())
        .all(|f| factory_available(f))
    {
        return;
    }
    let made: Vec<String> = build_elements(&adapters, "thumb")
        .expect("elements")
        .iter()
        .filter_map(|e| e.factory().map(|f| f.name().to_string()))
        .collect();
    assert_eq!(
        made,
        [
            "glupload",
            "glcolorconvert",
            "glcolorscale",
            "glcolorconvert",
            "gldownload",
            "capsfilter"
        ]
    );
}
