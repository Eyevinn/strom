// The WHIP ingest page (backend/static/whip/ingest.html), loaded unmodified in Chromium
// with its fake camera and microphone (see playwright.config.js). The WHIP server is
// stood in for by a second page that answers the offer.
const { test, expect } = require('@playwright/test');
const { ORIGIN, serve, openAnswerer } = require('./pw_helpers');

test('Connect sends an offer with audio and video, Disconnect ends the session', async ({ browser }) => {
    const context = await browser.newContext();
    // Receive only, as a WHIP server does.
    const answerer = await openAnswerer(context, { video: 0, audio: 0 });
    const offers = [];
    const deleted = [];
    await serve(context, {
        api: async (request, url) => {
            if (url.pathname === '/api/whip-endpoints') {
                return { json: [{ endpoint_id: 'test-stream', mode: 'receive' }] };
            }
            if (url.pathname === '/whip/test-stream' && request.method() === 'POST') {
                const offer = request.postData();
                offers.push({ contentType: request.headers()['content-type'], sdp: offer });
                const sdp = await answerer.evaluate((o) => window.answer(o), offer);
                return {
                    status: 201,
                    headers: { 'Content-Type': 'application/sdp', Location: '/whip/test-stream/session-1' },
                    body: sdp,
                };
            }
            if (url.pathname === '/whip/test-stream/session-1' && request.method() === 'DELETE') {
                deleted.push(url.pathname);
                return { status: 200 };
            }
        },
    });
    const page = await context.newPage();
    await page.goto(ORIGIN + '/player/whip-ingest');

    // The page asks for the camera and microphone on load; Connect is enabled once it has them.
    await expect(page.locator('#btnConnect')).toBeEnabled();
    const local = await page.evaluate(() => {
        const s = document.getElementById('localVideo').srcObject;
        return { video: s.getVideoTracks().length, audio: s.getAudioTracks().length };
    });
    expect(local).toEqual({ video: 1, audio: 1 });

    await expect(page.locator('#endpointSelect option[value="/whip/test-stream"]')).toHaveCount(1);
    await page.selectOption('#endpointSelect', '/whip/test-stream');
    await page.click('#btnConnect');
    await expect(page.locator('#status')).toHaveText(/Connected/);

    expect(offers).toHaveLength(1);
    expect(offers[0].contentType).toBe('application/sdp');
    // One audio and one video section, both sent by the page.
    const sections = offers[0].sdp.split(/^m=/m).slice(1);
    const kinds = sections.map((m) => m.split(' ')[0]).sort();
    expect(kinds).toEqual(['audio', 'video']);
    for (const m of sections) expect(m).toMatch(/^a=sendonly\r?$/m);

    await page.click('#btnDisconnect');
    await expect(page.locator('#status')).toHaveText('Disconnected');
    await expect.poll(() => deleted).toEqual(['/whip/test-stream/session-1']);
    // The preview stays up so the user can connect again; the buttons say so.
    await expect(page.locator('#btnConnect')).toBeEnabled();
    await expect(page.locator('#btnDisconnect')).toBeDisabled();
    await context.close();
});
