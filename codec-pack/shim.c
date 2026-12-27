/* muud view codec pack: the few functions the app calls, on top of FFmpeg.
 *
 * FFmpeg's own structures change between versions; this interface does not
 * (MC_ABI goes up when it does), so the app needs no FFmpeg headers.
 *
 * One handle belongs to one thread at a time. No function keeps pointers it
 * was given. This file: MIT, like the app. The DLL it becomes: LGPL 2.1+,
 * because FFmpeg is linked into it (see README.md in this folder).
 */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <math.h>
#include <stdint.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavformat/avformat.h>
#include <libavutil/avstring.h>
#include <libavutil/display.h>
#include <libavutil/imgutils.h>
#include <libavutil/mem.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>

#define MC_ABI 1
#define API __declspec(dllexport)
/* Sound is handed out as 48 kHz stereo floats. */
#define RATE 48000
/* Largest frame accepted, against hostile sizes (as in the app). */
#define MAX_PIXELS (1 << 27)
/* Compressed data kept for the stream that is not being read. */
#define QUEUE_MAX (128 << 20)
#define IO_BUFFER (256 << 10)

typedef struct mc_info {
    double duration; /* seconds, 0 if unknown */
    double fps;      /* 0 if unknown */
    int32_t width, height;
    int32_t sar_num, sar_den; /* shape of a pixel */
    int32_t turns;            /* clockwise quarter turns to look upright */
    int32_t has_audio;
    char codec[32];
} mc_info;

typedef struct Node {
    AVPacket *pkt;
    struct Node *next;
} Node;

typedef struct Queue {
    Node *head, *tail;
    int64_t bytes;
} Queue;

typedef struct Stream {
    AVStream *st;
    AVCodecContext *dec;
    Queue queue;
    int flushed; /* the end was sent to the decoder */
} Stream;

typedef struct mc {
    HANDLE file;
    AVIOContext *io;
    AVFormatContext *fmt;
    Stream video, audio;
    int eof;
    double start;     /* the file's first timestamp */
    double skip_to;   /* after a seek: earlier frames are not shown */
    double audio_skip;
    double next_pts, next_audio;
    AVFrame *raw;     /* from the decoder */
    AVFrame *shown;   /* the frame mc_convert works on */
    AVFrame *sound;
    SwsContext *sws, *shrink;
    AVFrame *small;
    SwrContext *swr;
    AVFilterGraph *graph; /* deinterlacing, made when first needed */
    AVFilterContext *src, *sink;
    int graph_w, graph_h, graph_fmt, draining;
} mc;

/* ---- the file ---------------------------------------------------------- */

static int io_read(void *p, uint8_t *buf, int size) {
    DWORD n = 0;
    if (!ReadFile(((mc *)p)->file, buf, (DWORD)size, &n, NULL)) return AVERROR(EIO);
    return n ? (int)n : AVERROR_EOF;
}

static int64_t io_seek(void *p, int64_t pos, int whence) {
    HANDLE f = ((mc *)p)->file;
    LARGE_INTEGER to, at;
    whence &= ~AVSEEK_FORCE;
    if (whence == AVSEEK_SIZE) return GetFileSizeEx(f, &at) ? at.QuadPart : AVERROR(EIO);
    to.QuadPart = pos;
    DWORD how = whence == SEEK_SET ? FILE_BEGIN : whence == SEEK_CUR ? FILE_CURRENT : FILE_END;
    return SetFilePointerEx(f, to, &at, how) ? at.QuadPart : AVERROR(EIO);
}

/* ---- packets ------------------------------------------------------------ */

static AVPacket *queue_pop(Queue *q) {
    Node *n = q->head;
    if (!n) return NULL;
    AVPacket *p = n->pkt;
    q->head = n->next;
    if (!q->head) q->tail = NULL;
    q->bytes -= p->size;
    av_free(n);
    return p;
}

static void queue_clear(Queue *q) {
    AVPacket *p;
    while ((p = queue_pop(q))) av_packet_free(&p);
}

static int queue_push(Queue *q, AVPacket *p) {
    Node *n = av_mallocz(sizeof(*n));
    if (!n) return AVERROR(ENOMEM);
    n->pkt = p;
    if (q->tail) q->tail->next = n; else q->head = n;
    q->tail = n;
    q->bytes += p->size;
    while (q->bytes > QUEUE_MAX && q->head != q->tail) {
        AVPacket *old = queue_pop(q);
        av_packet_free(&old);
    }
    return 0;
}

/* The next packet of `s`; packets of the other stream are kept for it. */
static AVPacket *next_packet(mc *m, Stream *s) {
    while (!s->queue.head && !m->eof) {
        AVPacket *p = av_packet_alloc();
        if (!p) return NULL;
        if (av_read_frame(m->fmt, p) < 0) {
            /* The end, or damage that cannot be read past. */
            av_packet_free(&p);
            m->eof = 1;
            break;
        }
        Stream *to = p->stream_index == m->video.st->index ? &m->video
                   : m->audio.st && p->stream_index == m->audio.st->index ? &m->audio : NULL;
        if (!to || queue_push(&to->queue, p) < 0) av_packet_free(&p);
    }
    return queue_pop(&s->queue);
}

/* 1: a frame, 0: the end, <0: an error the stream does not recover from. */
static int decode(mc *m, Stream *s, AVFrame *out) {
    for (;;) {
        int r = avcodec_receive_frame(s->dec, out);
        if (r >= 0) return 1;
        if (r == AVERROR_EOF) return 0;
        if (r != AVERROR(EAGAIN)) {
            /* A damaged picture: go on with the next one. */
            if (s->flushed) return 0;
        }
        AVPacket *p = next_packet(m, s);
        if (!p) {
            if (s->flushed) return 0;
            s->flushed = 1;
        }
        r = avcodec_send_packet(s->dec, p);
        av_packet_free(&p);
        if (r == AVERROR(ENOMEM)) return r;
    }
}

static int open_stream(mc *m, Stream *s, enum AVMediaType type, int threads) {
    const AVCodec *c = NULL;
    int i = av_find_best_stream(m->fmt, type, -1, m->video.st ? m->video.st->index : -1, &c, 0);
    if (i < 0) return i;
    AVStream *st = m->fmt->streams[i];
    if (st->disposition & AV_DISPOSITION_ATTACHED_PIC) return AVERROR_STREAM_NOT_FOUND;
    AVCodecContext *d = avcodec_alloc_context3(c);
    if (!d) return AVERROR(ENOMEM);
    int r = avcodec_parameters_to_context(d, st->codecpar);
    if (r >= 0) {
        d->pkt_timebase = st->time_base;
        d->max_pixels = MAX_PIXELS;
        d->thread_count = threads;
        r = avcodec_open2(d, c, NULL);
    }
    if (r < 0) {
        avcodec_free_context(&d);
        return r;
    }
    s->st = st;
    s->dec = d;
    st->discard = AVDISCARD_DEFAULT;
    return 0;
}

/* ---- opening and closing -------------------------------------------------- */

API int mc_abi(void) { return MC_ABI; }

API const char *mc_version(void) { return av_version_info(); }

API void mc_close(mc *m) {
    if (!m) return;
    avfilter_graph_free(&m->graph);
    sws_free_context(&m->sws);
    sws_free_context(&m->shrink);
    av_frame_free(&m->small);
    swr_free(&m->swr);
    av_frame_free(&m->raw);
    av_frame_free(&m->shown);
    av_frame_free(&m->sound);
    queue_clear(&m->video.queue);
    queue_clear(&m->audio.queue);
    avcodec_free_context(&m->video.dec);
    avcodec_free_context(&m->audio.dec);
    avformat_close_input(&m->fmt);
    if (m->io) {
        av_freep(&m->io->buffer);
        avio_context_free(&m->io);
    }
    if (m->file != INVALID_HANDLE_VALUE) CloseHandle(m->file);
    av_free(m);
}

static void say(char *err, int len, const char *what) {
    if (err && len > 0) av_strlcpy(err, what, len);
}

/* `threads`: 0 picks by the number of cores. On failure `err` says why, and
 * `codec` (32 bytes) names the video format if that much was found out. */
API mc *mc_open(const wchar_t *path, int want_audio, int threads, char *codec, char *err, int errlen) {
    av_log_set_level(AV_LOG_QUIET);
    mc *m = av_mallocz(sizeof(*m));
    if (!m) return NULL;
    m->skip_to = m->audio_skip = -1e18;
    m->file = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                          NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (m->file == INVALID_HANDLE_VALUE) {
        say(err, errlen, "cannot open the file");
        goto fail;
    }
    uint8_t *buf = av_malloc(IO_BUFFER);
    if (!buf) goto fail;
    m->io = avio_alloc_context(buf, IO_BUFFER, 0, m, io_read, NULL, io_seek);
    if (!m->io) {
        av_free(buf);
        goto fail;
    }
    m->raw = av_frame_alloc();
    m->shown = av_frame_alloc();
    m->sound = av_frame_alloc();
    m->sws = sws_alloc_context();
    m->shrink = sws_alloc_context();
    m->small = av_frame_alloc();
    m->fmt = avformat_alloc_context();
    if (!m->raw || !m->shown || !m->sound || !m->sws || !m->shrink || !m->small || !m->fmt)
        goto fail;
    m->sws->threads = m->shrink->threads = 0;
    /* HDR is brought into the range of a normal screen instead of clipped. */
    m->sws->intent = SWS_INTENT_PERCEPTUAL;
    m->sws->flags = m->shrink->flags = SWS_BILINEAR;
    m->fmt->pb = m->io;
    m->fmt->flags |= AVFMT_FLAG_CUSTOM_IO | AVFMT_FLAG_GENPTS;
    if (avformat_open_input(&m->fmt, NULL, NULL, NULL) < 0) {
        say(err, errlen, "not a video the codec pack knows");
        goto fail;
    }
    if (avformat_find_stream_info(m->fmt, NULL) < 0) {
        say(err, errlen, "damaged video");
        goto fail;
    }
    for (unsigned i = 0; i < m->fmt->nb_streams; i++) {
        AVStream *st = m->fmt->streams[i];
        if (codec && !codec[0] && st->codecpar->codec_type == AVMEDIA_TYPE_VIDEO)
            av_strlcpy(codec, avcodec_get_name(st->codecpar->codec_id), 32);
        st->discard = AVDISCARD_ALL;
    }
    if (open_stream(m, &m->video, AVMEDIA_TYPE_VIDEO, threads) < 0) {
        say(err, errlen, codec && codec[0] ? "the codec pack has no decoder for this video"
                                           : "no picture in this file");
        goto fail;
    }
    /* A file whose sound cannot be decoded still plays, silently. */
    if (want_audio && open_stream(m, &m->audio, AVMEDIA_TYPE_AUDIO, 1) >= 0) {
        AVCodecContext *a = m->audio.dec;
        if (a->sample_rate <= 0 || a->ch_layout.nb_channels <= 0) {
            avcodec_free_context(&m->audio.dec);
            m->audio.st->discard = AVDISCARD_ALL;
            m->audio.st = NULL;
        }
    }
    if (m->fmt->start_time != AV_NOPTS_VALUE) m->start = m->fmt->start_time / (double)AV_TIME_BASE;
    return m;
fail:
    if (err && errlen > 0 && !err[0]) say(err, errlen, "out of memory");
    mc_close(m);
    return NULL;
}

API void mc_get_info(mc *m, mc_info *out) {
    memset(out, 0, sizeof(*out));
    AVStream *st = m->video.st;
    AVCodecParameters *par = st->codecpar;
    if (m->fmt->duration > 0) out->duration = m->fmt->duration / (double)AV_TIME_BASE;
    AVRational r = av_guess_frame_rate(m->fmt, st, NULL);
    if (r.num > 0 && r.den > 0) out->fps = av_q2d(r);
    out->width = m->video.dec->width;
    out->height = m->video.dec->height;
    AVRational sar = av_guess_sample_aspect_ratio(m->fmt, st, NULL);
    out->sar_num = sar.num > 0 && sar.den > 0 ? sar.num : 1;
    out->sar_den = sar.num > 0 && sar.den > 0 ? sar.den : 1;
    const AVPacketSideData *sd = av_packet_side_data_get(
        par->coded_side_data, par->nb_coded_side_data, AV_PKT_DATA_DISPLAYMATRIX);
    if (sd && sd->size >= 9 * 4) {
        /* FFmpeg counts counterclockwise. */
        double a = av_display_rotation_get((const int32_t *)sd->data);
        if (!isnan(a)) out->turns = (((int)lround(-a / 90.0)) % 4 + 4) % 4;
    }
    out->has_audio = m->audio.dec != NULL;
    av_strlcpy(out->codec, avcodec_get_name(par->codec_id), sizeof(out->codec));
}

/* ---- reading --------------------------------------------------------------- */

/* Goes to `t` seconds: the next frame is the one on screen at that time. */
API int mc_seek(mc *m, double t) {
    int64_t ts = llrint((t + m->start) * AV_TIME_BASE);
    int r = avformat_seek_file(m->fmt, -1, INT64_MIN, ts, ts, 0);
    if (r < 0) r = avformat_seek_file(m->fmt, -1, INT64_MIN, ts, INT64_MAX, AVSEEK_FLAG_ANY);
    if (r < 0) return r;
    queue_clear(&m->video.queue);
    queue_clear(&m->audio.queue);
    avcodec_flush_buffers(m->video.dec);
    if (m->audio.dec) avcodec_flush_buffers(m->audio.dec);
    m->video.flushed = m->audio.flushed = m->eof = 0;
    avfilter_graph_free(&m->graph);
    m->draining = 0;
    swr_free(&m->swr);
    m->skip_to = m->audio_skip = t;
    m->next_pts = m->next_audio = t;
    return 0;
}

static double seconds(mc *m, AVStream *st, int64_t ts) { return ts * av_q2d(st->time_base) - m->start; }

/* Interlaced video (DVDs, camcorders) shown as it is has comb-like edges. */
static int deinterlacer(mc *m, const AVFrame *f) {
    char args[256];
    AVRational tb = m->video.st->time_base;
    AVFilterInOut *in = avfilter_inout_alloc(), *out = avfilter_inout_alloc();
    int r = AVERROR(ENOMEM);
    m->graph = avfilter_graph_alloc();
    if (!m->graph || !in || !out) goto end;
    snprintf(args, sizeof(args),
             "video_size=%dx%d:pix_fmt=%d:time_base=%d/%d:pixel_aspect=1/1:colorspace=%d:range=%d",
             f->width, f->height, f->format, tb.num, tb.den, f->colorspace, f->color_range);
    r = avfilter_graph_create_filter(&m->src, avfilter_get_by_name("buffer"), "in", args, NULL, m->graph);
    if (r < 0) goto end;
    r = avfilter_graph_create_filter(&m->sink, avfilter_get_by_name("buffersink"), "out", NULL, NULL, m->graph);
    if (r < 0) goto end;
    out->name = av_strdup("in");
    out->filter_ctx = m->src;
    in->name = av_strdup("out");
    in->filter_ctx = m->sink;
    r = avfilter_graph_parse_ptr(m->graph, "yadif=mode=send_frame:deint=interlaced", &in, &out, NULL);
    if (r >= 0) r = avfilter_graph_config(m->graph, NULL);
    m->graph_w = f->width;
    m->graph_h = f->height;
    m->graph_fmt = f->format;
end:
    avfilter_inout_free(&in);
    avfilter_inout_free(&out);
    if (r < 0) avfilter_graph_free(&m->graph);
    return r;
}

/* The next picture, deinterlaced where needed, into m->shown. */
static int picture(mc *m) {
    for (;;) {
        av_frame_unref(m->shown);
        if (m->graph) {
            int r = av_buffersink_get_frame(m->sink, m->shown);
            if (r >= 0) {
                /* yadif counts in half steps. */
                if (m->shown->pts != AV_NOPTS_VALUE)
                    m->shown->pts = av_rescale_q(m->shown->pts, av_buffersink_get_time_base(m->sink),
                                                 m->video.st->time_base);
                return 1;
            }
            if (r != AVERROR(EAGAIN) || m->draining) {
                avfilter_graph_free(&m->graph);
                if (m->draining) {
                    m->draining = 0;
                    if (!m->raw->buf[0]) return 0;
                    /* The size changed: its first frame waits in raw. */
                    av_frame_move_ref(m->shown, m->raw);
                    return 1;
                }
            }
        }
        av_frame_unref(m->raw);
        int r = decode(m, &m->video, m->raw);
        if (r < 0) return r;
        if (r > 0) m->raw->pts = m->raw->best_effort_timestamp;
        if (!m->graph) {
            if (r == 0) return 0;
            if (!(m->raw->flags & AV_FRAME_FLAG_INTERLACED) || deinterlacer(m, m->raw) < 0) {
                av_frame_move_ref(m->shown, m->raw);
                return 1;
            }
        }
        if (r == 0 || m->raw->width != m->graph_w || m->raw->height != m->graph_h ||
            m->raw->format != m->graph_fmt) {
            m->draining = 1;
            if (av_buffersrc_add_frame(m->src, NULL) < 0) avfilter_graph_free(&m->graph);
        } else if (av_buffersrc_add_frame(m->src, m->raw) < 0) {
            avfilter_graph_free(&m->graph);
        }
    }
}

/* Decodes the next frame. 1: there is one, shown from `pts`; 0: the end. */
API int mc_video(mc *m, double *pts) {
    AVRational rate = av_guess_frame_rate(m->fmt, m->video.st, NULL);
    double step = rate.num > 0 && rate.den > 0 ? av_q2d(av_inv_q(rate)) : 0.04;
    for (;;) {
        int r = picture(m);
        if (r <= 0) return r;
        double t = m->next_pts;
        if (m->shown->pts != AV_NOPTS_VALUE) t = seconds(m, m->video.st, m->shown->pts);
        m->next_pts = t + step;
        /* Half a frame of tolerance for rounded timestamps. */
        if (t + step * 0.5 < m->skip_to) continue;
        m->skip_to = -1e18;
        *pts = t;
        return 1;
    }
}

/* The size and pixel shape of the frame mc_video found (they can change). */
API void mc_frame_size(mc *m, int32_t *w, int32_t *h) {
    *w = m->shown->width;
    *h = m->shown->height;
}

/* Changing the colours of HDR is slow and is done at the size of the source:
 * larger frames are made smaller first. */
static AVFrame *shrunk(mc *m, AVFrame *s, int w, int h) {
    AVFrame *d = m->small;
    if ((int64_t)w * h >= (int64_t)s->width * s->height) return s;
    if (d->width != w || d->height != h || !d->buf[0]) {
        av_frame_unref(d);
        d->width = w;
        d->height = h;
        d->format = AV_PIX_FMT_YUV420P10;
        if (av_frame_get_buffer(d, 0) < 0) return s;
    }
    if (av_frame_copy_props(d, s) < 0) return s;
    return sws_scale_frame(m->shrink, d, s) < 0 ? s : d;
}

/* Draws the current frame, scaled to w x h, as RGBA rows without gaps. */
API int mc_convert(mc *m, int32_t w, int32_t h, uint8_t *rgba) {
    AVFrame *s = m->shown;
    if (w <= 0 || h <= 0 || !s->buf[0]) return AVERROR(EINVAL);
    AVFrame *d = av_frame_alloc();
    if (!d) return AVERROR(ENOMEM);
    d->width = w;
    d->height = h;
    d->format = AV_PIX_FMT_RGBA;
    d->data[0] = rgba;
    d->linesize[0] = w * 4;
    d->color_range = AVCOL_RANGE_JPEG;
    d->colorspace = AVCOL_SPC_RGB;
    d->color_primaries = AVCOL_PRI_BT709;
    int hdr = s->color_trc == AVCOL_TRC_SMPTE2084 || s->color_trc == AVCOL_TRC_ARIB_STD_B67;
    if (hdr) {
        s = shrunk(m, s, w, h);
        d->color_trc = AVCOL_TRC_IEC61966_2_1;
    } else {
        /* As video players do: only the matrix and the range are applied. */
        d->color_trc = s->color_trc;
        d->color_primaries = s->color_primaries;
        /* Unmarked files: HD is BT.709, smaller is BT.601. */
        if (s->colorspace == AVCOL_SPC_UNSPECIFIED)
            s->colorspace = s->height >= 720 ? AVCOL_SPC_BT709 : AVCOL_SPC_SMPTE170M;
    }
    int r = sws_scale_frame(m->sws, d, s);
    const AVPixFmtDescriptor *pf = av_pix_fmt_desc_get(s->format);
    if (r >= 0 && pf && (pf->flags & (AV_PIX_FMT_FLAG_ALPHA | AV_PIX_FMT_FLAG_PAL)))
        for (int64_t i = 0; i < (int64_t)w * h; i++) rgba[i * 4 + 3] = 255;
    av_frame_free(&d);
    return r < 0 ? r : 0;
}

/* Up to `frames` stereo samples into `out`. Returns how many, 0 at the end;
 * `pts` is the time of the first. `frames` must be at least 16384. */
API int mc_audio(mc *m, float *out, int32_t frames, double *pts) {
    if (!m->audio.dec) return 0;
    for (;;) {
        av_frame_unref(m->sound);
        int r = decode(m, &m->audio, m->sound);
        if (r <= 0) return r;
        AVFrame *f = m->sound;
        if (f->sample_rate <= 0 || f->ch_layout.nb_channels <= 0 || f->nb_samples <= 0) continue;
        double t = m->next_audio;
        if (f->best_effort_timestamp != AV_NOPTS_VALUE)
            t = seconds(m, m->audio.st, f->best_effort_timestamp);
        double len = f->nb_samples / (double)f->sample_rate;
        m->next_audio = t + len;
        if (t + len <= m->audio_skip) continue;
        uint8_t *o[1] = {(uint8_t *)out};
        int n = -1;
        for (int again = 0; again < 2 && n < 0; again++) {
            if (!m->swr) {
                AVChannelLayout stereo = AV_CHANNEL_LAYOUT_STEREO, in = {0};
                if (f->ch_layout.order == AV_CHANNEL_ORDER_UNSPEC)
                    av_channel_layout_default(&in, f->ch_layout.nb_channels);
                else
                    av_channel_layout_copy(&in, &f->ch_layout);
                r = swr_alloc_set_opts2(&m->swr, &stereo, AV_SAMPLE_FMT_FLT, RATE, &in, f->format,
                                        f->sample_rate, 0, NULL);
                av_channel_layout_uninit(&in);
                if (r < 0 || swr_init(m->swr) < 0) {
                    swr_free(&m->swr);
                    return AVERROR(EINVAL);
                }
            }
            n = swr_convert(m->swr, o, frames, (const uint8_t *const *)f->extended_data, f->nb_samples);
            if (n < 0) swr_free(&m->swr);
        }
        if (n <= 0) continue;
        if (t < m->audio_skip) {
            /* Cut to the sample, so sound and picture agree after a seek. */
            int cut = (int)lrint((m->audio_skip - t) * RATE);
            if (cut >= n) continue;
            memmove(out, out + cut * 2, (size_t)(n - cut) * 2 * sizeof(float));
            n -= cut;
            t = m->audio_skip;
        }
        m->audio_skip = -1e18;
        *pts = t;
        return n;
    }
}
