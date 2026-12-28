// The WHEP player page (backend/static/whep/player.html), loaded unmodified in Chromium
// with the autoplay policy that real browsers enforce. The server is stood in for by a
// second page that answers the page's offer with real RTCPeerConnection senders.
//
// What these guard is what the listener hears: which element carries the audio, that
// it is unmuted after the click, and that the stream really arrives. The #811 fix
// (b5eac5a6) is the reason: the audible element used to stay muted or hidden.
const { test, expect } = require('@playwright/test');
const { ORIGIN, serve, openAnswerer } = require('./pw_helpers');

async function playStream(browser, { numVideo, numAudio }) {
    const context = await browser.newContext();
    const answerer = await openAnswerer(context, { video: numVideo, audio: numAudio });
    const deleted = [];
    await serve(context, {
        api: async (request, url) => {
            if (url.pathname === '/api/whep-streams') {
                return {
                    json: {
                        streams: [{ endpoint_id: 'test-stream', num_audio_tracks: numAudio, num_video_tracks: numVideo }],
                    },
                };
            }
            if (url.pathname === '/whep/test-stream' && request.method() === 'POST') {
                const offer = request.postData();
                const sdp = await answerer.evaluate((o) => window.answer(o), offer);
                return {
                    status: 201,
                    headers: { 'Content-Type': 'application/sdp', Location: '/whep/test-stream/session-1' },
                    body: sdp,
                };
            }
            if (url.pathname === '/whep/test-stream/session-1' && request.method() === 'DELETE') {
                deleted.push(url.pathname);
                return { status: 200 };
            }
        },
    });
    const page = await context.newPage();
    await page.goto(ORIGIN + '/player/whep');
    return { context, page, deleted };
}

// The state of both media elements, as the listener experiences it.
function snapshot(page) {
    return page.evaluate(() =>
        ['audio', 'video'].map((id) => {
            const el = document.getElementById(id);
            const stream = el.srcObject;
            const audio = stream ? stream.getAudioTracks() : [];
            const video = stream ? stream.getVideoTracks() : [];
            return {
                id,
                muted: el.muted,
                volume: el.volume,
                paused: el.paused,
                currentTime: el.currentTime,
                liveAudio: audio.filter((t) => t.readyState === 'live' && !t.muted).length,
                liveVideo: video.filter((t) => t.readyState === 'live').length,
            };
        }),
    );
}

async function connectAndUnmute(page) {
    // The page is served without `?endpoint=`, which would make it connect by itself
    // 500 ms after load: the listener types the URL and presses Connect.
    await page.fill('#endpoint', ORIGIN + '/whep/test-stream');
    await page.click('#connectBtn');
    await expect(page.locator('#status')).toHaveText(/Connected/);
    // Until the click, the policy only lets muted media play: the page starts muted.
    const before = await snapshot(page);
    expect(before.every((e) => e.muted)).toBe(true);
    await page.click('#muteBtn');
}

test('one video + audio stream: the element that carries the audio is audible', async ({ browser }) => {
    const { context, page } = await playStream(browser, { numVideo: 1, numAudio: 1 });
    await connectAndUnmute(page);

    // Wait for media: the tracks are unmuted once RTP flows, and the video element plays.
    await expect
        .poll(async () => {
            const video = (await snapshot(page)).find((e) => e.id === 'video');
            return video.liveAudio > 0 && video.liveVideo === 1 && !video.paused && video.currentTime > 0;
        })
        .toBe(true);

    const audible = (await snapshot(page)).filter((e) => e.liveAudio > 0);
    expect(audible.length).toBeGreaterThan(0);
    for (const el of audible) {
        expect(el.muted, el.id + ' muted').toBe(false);
        expect(el.volume, el.id + ' volume').toBeGreaterThan(0);
        expect(el.paused, el.id + ' paused').toBe(false);
    }
    // With one video and one audio track the video element carries both (see the
    // comment above earMuted in player.html), so it is among the audible elements.
    expect(audible.map((e) => e.id)).toContain('video');
    // The mute button agrees with what the elements do.
    await expect(page.locator('#muteBtn')).not.toHaveClass(/muted/);
    await context.close();
});

test('multi-video stream: audio stays audible on the audio element, video on the video element', async ({ browser }) => {
    const { context, page } = await playStream(browser, { numVideo: 2, numAudio: 1 });
    await connectAndUnmute(page);

    await expect(page.locator('#videoTrackGroup')).toBeVisible();
    await expect(page.locator('#videoTrackSelect option')).toHaveCount(2);

    await expect
        .poll(async () => {
            const [audio, video] = await snapshot(page);
            return audio.liveAudio > 0 && !audio.paused && audio.currentTime > 0 && video.liveVideo === 1 && !video.paused;
        })
        .toBe(true);

    const [audio, video] = await snapshot(page);
    expect(audio.muted, 'audio muted').toBe(false);
    expect(audio.volume, 'audio volume').toBeGreaterThan(0);
    // Multi-video: the video element is fed a video-only stream.
    expect(video.liveAudio).toBe(0);

    // Switching the video track keeps the sound and replaces the picture.
    await page.selectOption('#videoTrackSelect', '1');
    await expect.poll(async () => (await snapshot(page))[1].liveVideo).toBe(1);
    const after = await snapshot(page);
    expect(after[0].muted).toBe(false);
    expect(after[0].paused).toBe(false);
    await context.close();
});

test('the volume slider reaches the audible element, and Disconnect ends the session', async ({ browser }) => {
    const { context, page, deleted } = await playStream(browser, { numVideo: 1, numAudio: 1 });
    await connectAndUnmute(page);
    await page.locator('#volumeSlider').fill('40');
    await expect
        .poll(async () => (await snapshot(page)).filter((e) => e.liveAudio > 0).map((e) => e.volume))
        .toContain(0.4);

    await page.click('#disconnectBtn');
    await expect(page.locator('#connectBtn')).toBeEnabled();
    // The page's own button state does not wait for the DELETE, so poll for it.
    await expect.poll(() => deleted).toEqual(['/whep/test-stream/session-1']);
    const after = await snapshot(page);
    for (const el of after) expect(el.liveAudio).toBe(0);
    await context.close();
});
