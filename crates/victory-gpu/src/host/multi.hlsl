#define RS "DescriptorTable(SRV(t0, numDescriptors=7), visibility=SHADER_VISIBILITY_PIXEL), RootConstants(num32BitConstants=24,b0,visibility=SHADER_VISIBILITY_PIXEL), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP), StaticSampler(s1, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"

Texture2D<float4> previous : register(t0);
Texture2D<float4> current : register(t1);
Texture2D<float2> motion : register(t2);
Texture2D<float> depth : register(t3);
Texture2D<float2> previous_motion : register(t4);
Texture2D<float> previous_depth : register(t5);
Texture2D<float4> overlay : register(t6);
SamplerState linear_sampler : register(s0);
SamplerState point_sampler : register(s1);

cbuffer Settings : register(b0) {
    float2 motion_to_uv;
    float2 motion_rect;
    float2 previous_motion_to_uv;
    float2 previous_motion_rect;
    float2 depth_rect;
    float2 previous_depth_rect;
    float2 jitter_delta;
    float2 previous_jitter_delta;
    float2 output_size;
    float fraction;
    float separate_hud;
    float inverted_depth;
    float history_velocity_valid;
    float previous_to_current_ms;
    // How far the picture search may reach for a shift of our own, in output
    // pixels. Zero leaves the title's vectors as the only source of motion.
    float flow_radius;
};

// The neighbours whose vectors can reach this pixel, and the shifts the picture
// search tries: the four sides at one step, the four corners at another.
static const float2 near_taps[4] = { float2(1, 0), float2(-1, 0), float2(0, 1), float2(0, -1) };
static const float2 flow_taps[8] = {
    float2(1, 0), float2(-1, 0), float2(0, 1), float2(0, -1),
    float2(1, 1), float2(1, -1), float2(-1, 1), float2(-1, -1),
};

struct Vertex { float4 at : SV_Position; float2 uv : TEXCOORD0; };

[RootSignature(RS)]
Vertex vs(uint id : SV_VertexID) {
    Vertex v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.at = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}

bool in_screen(float2 uv) { return all(uv >= 0) && all(uv < 1); }
float maximum(float2 v) { return max(v.x, v.y); }
float maximum_rgb(float3 v) { return max(v.x, max(v.y, v.z)); }

float newer_depth(float2 uv) { return depth.SampleLevel(point_sampler, uv * depth_rect, 0); }
float older_depth(float2 uv) { return previous_depth.SampleLevel(point_sampler, uv * previous_depth_rect, 0); }

// Whether two depths are one surface. The band between agreeing and not is what
// keeps a borderline pixel from deciding one way on this frame and the other way
// on the next, which is the flicker a threshold alone cannot avoid.
float surface_weight(float a, float b) {
    float tolerance = max(0.00002, 0.045 * max(abs(a), abs(b)));
    return 1.0 - smoothstep(tolerance, 3 * tolerance, abs(a - b));
}

// Whether two colours are one content. Dark areas dither by a few units, so the
// floor does not follow their own level: a night sky must not be judged a new
// surface every other frame.
float match_weight(float3 a, float3 b) {
    float level = max(maximum_rgb(a), maximum_rgb(b));
    return 1.0 - smoothstep(0.02 + 0.05 * level, 0.06 + 0.14 * level, maximum_rgb(abs(a - b)));
}

// How far a filtered read sits from the texel it names: the part of the sample
// that belongs to a neighbour rather than to the surface under it.
float straddle(float3 filtered, float3 whole) {
    return maximum_rgb(abs(filtered - whole));
}

/// What the surface moved between the two frames, without the camera's dither.
/// The distinction is the whole of it: the dither is a difference of sample
/// phase, so it says where in the *older* picture this pixel's content lies and
/// nothing about where the picture is on the screen. Read as motion it slides
/// the generated image a third of a texel with the phase and back again the next
/// pair, which is the shimmer a still scene gets with nothing in it moving.
float2 motion_of(float2 uv) {
    return motion.SampleLevel(point_sampler, saturate(uv) * motion_rect, 0) * motion_to_uv;
}

float2 velocity(float2 uv) {
    return motion_of(uv) - jitter_delta;
}

// Motion is backward in both input frames. The older vector predicts a seed
// only; the newer vector must still map that seed back to the older frame.
float2 predict(float2 uv) {
    return (previous_motion.SampleLevel(point_sampler, saturate(uv) * previous_motion_rect, 0)
        * previous_motion_to_uv - previous_jitter_delta) * previous_to_current_ms;
}

struct Match {
    float2 older;
    float2 newer;
    /// How far the surface itself moved, in uv, with the camera's dither left
    /// out: the part of the distance between the two pictures that is the
    /// surface's own, and so the only part there is anything to place.
    float2 travel;
    float older_depth;
    float newer_depth;
    float error;
    float trust;
    bool visible;
    bool same_surface;
};

/// A match from a shift taken as given: the intermediate pixel at `uv` sits
/// `fraction` of the way from `older` to `newer`, both in their own frame. The
/// shift is the whole distance between the two pictures' content, dither
/// included; `travel` is the part of it the surface really moved, and it alone
/// decides where the newer picture is read.
Match settle(float2 uv, float2 shift, float2 travel) {
    Match m = (Match)0;
    m.newer = uv - (1 - fraction) * travel;
    m.older = m.newer + shift;
    m.travel = travel;
    m.trust = 1;
    m.visible = in_screen(m.newer) && all(abs(shift) < 1);
    if (m.visible) {
        m.newer_depth = newer_depth(m.newer);
        if (in_screen(m.older)) {
            m.older_depth = older_depth(m.older);
            m.same_surface = abs(m.older_depth - m.newer_depth)
                <= max(0.00002, 0.045 * max(abs(m.older_depth), abs(m.newer_depth)));
        }
    }
    return m;
}

/// A match from the title's own vectors, refined until the trajectory closes on
/// itself: a vector read at the wrong place moves the sample and is re-read.
Match project(float2 uv, float2 seed) {
    Match m = (Match)0;
    float travel = 1 - fraction;
    // The trajectory is walked in the surface's own motion; the dither is added
    // once, to name where the older picture holds this pixel's content.
    float2 b = uv - travel * motion_of(seed);
    b = uv - travel * motion_of(b);
    m.travel = motion_of(b);
    m.older = b + m.travel - jitter_delta;
    m.newer = b;
    m.error = maximum(abs(b + travel * m.travel - uv) * output_size);
    float2 displacement = m.older - b;
    m.visible = in_screen(b) && all(abs(displacement) < 1) && m.error <= 0.75;
    if (m.visible) {
        // A trajectory that did not close is a guess, not a match.
        m.trust = 1.0 - smoothstep(0.2, 0.75, m.error);
        m.newer_depth = newer_depth(b);
        if (in_screen(m.older)) {
            m.older_depth = older_depth(m.older);
            // Compare two samples on the proposed trajectory. A depth
            // discontinuity is visibility loss, so it cannot authorize a blend.
            m.same_surface = abs(m.older_depth - m.newer_depth)
                <= max(0.00002, 0.045 * max(abs(m.older_depth), abs(m.newer_depth)));
        }
    }
    return m;
}

bool prefer(Match candidate, Match best) {
    if (!candidate.visible) { return false; }
    if (!best.visible) { return true; }
    if (candidate.same_surface != best.same_surface) { return candidate.same_surface; }
    if (candidate.same_surface) {
        // When both reproject cleanly to this pixel, keep the foreground.
        float separation = (candidate.newer_depth - best.newer_depth) * (inverted_depth != 0 ? 1 : -1);
        float tolerance = max(0.00002, 0.02 * max(abs(candidate.newer_depth), abs(best.newer_depth)));
        if (abs(separation) > tolerance) { return separation > 0; }
    }
    return candidate.error + 0.25 < best.error;
}

struct Blend {
    float3 older;
    float3 newer;
    float weight;
};

/// What to show of the older picture when the surface stood still and the camera
/// did not. The two pictures are then one scene seen through two different
/// footprints, and at this pixel the older one is the blurrier of the two:
/// mixing them is a wider filter than either went through, which takes the
/// contrast out of a wall's dither, a shadow's grain and the weave of cloth — and
/// takes it out by a different amount in each image of a pair, so the picture
/// breathes at the generator's rate instead of holding still. There is no motion
/// to place, so nothing is given up by showing the picture that was rendered at
/// the phase being shown.
///
/// It is the camera that has to be what separates them. A surface whose own
/// colour changed by a little — a light coming up, dither that really moves —
/// separates the two pictures with the camera standing still, and that is a
/// change to crossfade through, not a blur to refuse: with no dither between the
/// frames this hands the older picture back untouched.
///
/// The dither is a gate and not a scale. How far it moved says nothing about how
/// much contrast mixing the two pictures costs — a quarter of a texel is already
/// a different footprint — and a pull graded by it would be a different amount
/// of contrast in every pair, which is the breathing this is here to end.
float3 held(float2 travel, float3 older, float3 newer) {
    float still = (1.0 - smoothstep(0.05, 0.25, maximum(abs(travel) * output_size)))
        * saturate(20.0 * maximum(abs(jitter_delta) * output_size));
    return lerp(older, newer, still);
}

/// What a match is worth: the two pictures it reads, and how much of the older
/// one may reach the output. Depth and colour both only lower the weight, so a
/// candidate is never all or nothing.
///
/// The vectors' own match is filtered: it is the one path whose sample can fall
/// between texels, and reading the texel it really covers is what stops an edge
/// from snapping from frame to frame.
Blend judged(Match m) {
    Blend b = (Blend)0;
    if (!m.visible || !m.same_surface) { return b; }
    b.newer = current.SampleLevel(linear_sampler, m.newer, 0).rgb;
    b.older = previous.SampleLevel(linear_sampler, m.older, 0).rgb;
    b.weight = m.trust * surface_weight(m.older_depth, m.newer_depth) * match_weight(b.older, b.newer);
    b.older = held(m.travel, b.older, b.newer);
    return b;
}

/// The same judgement for a shift borrowed from a neighbour or found in the
/// pictures. It is a shift this pixel's own vectors never claimed, so it is
/// worth less than one that was: discounted, so a borrow can only win where it
/// explains the two pictures better than anything of this pixel's own, and a
/// bright neighbour can never simply overrule the surface that is standing there.
///
/// What the shift is worth is judged on the texels it names as well as on the
/// colours it will show, and on the two together: filtering alone averages a
/// surface the newer frame replaced into the quiet ones beside it and the borrow
/// looks like a match, and the texels alone approve a shift whose filtered colour
/// still carries the replaced surface a quarter of the way in. What settles it is
/// that a moving edge is reached across on both sides at once, so a borrow may
/// show a fraction of a texel and a rim that moves by less than a texel a frame
/// keeps its place instead of dropping the frame a step late.
Blend borrowed(Match m) {
    Blend b = (Blend)0;
    if (!m.visible || !m.same_surface) { return b; }
    float3 whole_older = previous.SampleLevel(point_sampler, m.older, 0).rgb;
    float3 whole_newer = current.SampleLevel(point_sampler, m.newer, 0).rgb;
    float agreement = match_weight(whole_older, whole_newer);
    if (agreement == 0) { return b; }
    b.newer = current.SampleLevel(linear_sampler, m.newer, 0).rgb;
    b.older = previous.SampleLevel(linear_sampler, m.older, 0).rgb;
    // Reaching across a boundary on one side alone drags an edge the other
    // picture does not have: the mixture is a replaced surface leaking into the
    // pixel beside it, and a little of it passes for dither. An edge that moves
    // reaches across on both sides by the same amount, because that is what a
    // covered fraction of a texel is, and that is the two pictures agreeing.
    float reaching = abs(straddle(b.older, whole_older) - straddle(b.newer, whole_newer));
    b.weight = 0.85 * surface_weight(m.older_depth, m.newer_depth) * min(
        min(match_weight(b.older, b.newer), agreement),
        1.0 - smoothstep(0.004, 0.02, reaching));
    b.older = held(m.travel, b.older, b.newer);
    return b;
}

/// The pixel's own answer for a surface that stands still. What stands still is
/// the surface and not the picture: the camera dithered between the two, so the
/// older one holds this pixel's content where the dither put it. Reading it at
/// the same place instead compares two different points of the scene and calls
/// the difference dither, which on a dithered wall is a darkening no picture
/// asked for; and where the dither puts the content off the picture there is
/// nothing to compare at all, so the edge of the screen was being blended with a
/// pixel that was never in it. The dither is kept out of the motion being judged
/// — it is the display position, which is `m.newer`, and stays where it was.
Blend standing(Match m) {
    Blend b = (Blend)0;
    float2 older = m.newer - jitter_delta;
    if (!m.visible || !in_screen(older)) { return b; }
    b.newer = current.SampleLevel(linear_sampler, m.newer, 0).rgb;
    b.older = previous.SampleLevel(linear_sampler, older, 0).rgb;
    b.weight = m.trust * min(
        match_weight(b.older, b.newer),
        match_weight(previous.SampleLevel(point_sampler, older, 0).rgb, current.SampleLevel(point_sampler, m.newer, 0).rgb));
    // Standing still is the hypothesis this answer is made of, so the surface's
    // own travel is nothing and only the camera's dither can be what separates
    // the two pictures.
    b.older = held(0, b.older, b.newer);
    return b;
}

float3 interpolate(float2 uv) {
    Match best = project(uv, uv);
    float2 previous_position = uv;
    float2 prediction = 0;
    if (history_velocity_valid != 0) {
        prediction = predict(uv);
        previous_position = uv + fraction * prediction;
        if (in_screen(previous_position) && all(abs(prediction) < 1)) {
            float2 from_previous = previous_position - predict(previous_position);
            if (maximum(abs(from_previous - best.newer) * output_size) > 1.0) {
                Match from_history = project(uv, from_previous);
                if (prefer(from_history, best)) { best = from_history; }
            }
        }
    }
    Blend blend = judged(best);

    if (blend.weight < 0.5 && flow_radius > 0) {
        // The vectors at this pixel do not explain it. Three places the shift
        // can still come from: not moving at all, the neighbour's vectors,
        // which belong to the surface that reaches here, and the pictures
        // themselves, for the content that carries no vectors at all. All of
        // them answer to depth and colour, so a silhouette is never dragged
        // over an unrelated surface.
        //
        // And nothing is borrowed over standing still: on a uniform patch a
        // neighbour's shift matches by accident, and taking it would move an
        // edge that no picture says moved. Standing still is therefore one of
        // the answers, not only the bar the others have to clear, and the pixel
        // keeps whichever of them explains the two pictures best.
        Blend still = standing(best);
        if (still.weight > blend.weight) { blend = still; }
        // A pixel whose own reprojection left the older picture has no content
        // there for anybody to find. What a borrowed or a searched shift matches
        // at that pixel is a guess across the edge of what the pair can see, and
        // on a repeating pattern — a wall's dither, a fence, a weave — it matches
        // the wrong period of it and darkens the border of the screen with a
        // colour neither picture holds there. The newer picture alone is the
        // honest answer where the older one has run out.
        if (in_screen(best.older)) {
            [unroll]
            for (int i = 0; i < 4; ++i) {
                float2 near = uv + near_taps[i] / output_size;
                Blend neighbour = borrowed(settle(uv, velocity(near), motion_of(near)));
                if (neighbour.weight > blend.weight) { blend = neighbour; }
            }
            if (blend.weight < 0.5) {
                float2 step = (flow_radius * 0.5) / output_size;
                Blend best_guess = (Blend)0;
                float4 guesses[8];
                [unroll]
                for (int i = 0; i < 8; ++i) {
                    float2 sought = flow_taps[i] * step;
                    Blend guess = borrowed(settle(uv, sought, sought));
                    guesses[i] = float4(guess.newer, guess.weight);
                    if (guess.weight > best_guess.weight) { best_guess = guess; }
                }
                // Repeated patterns can match in different places. If two
                // plausible answers would show different colours, let the
                // engine's vectors or current sample decide the pixel.
                float rival = 0;
                [unroll]
                for (int j = 0; j < 8; ++j) {
                    float difference = maximum_rgb(abs(best_guess.newer - guesses[j].rgb));
                    rival = max(rival, guesses[j].a * smoothstep(0.035, 0.085, difference));
                }
                float uniqueness = smoothstep(0.0, 0.14, best_guess.weight - rival);
                float confidence = best_guess.weight * uniqueness;
                if (confidence > blend.weight) {
                    blend = best_guess;
                    blend.weight = confidence;
                }
            }
        }
    }

    if (blend.weight <= 0) {
        // Only a pixel the vectors do not reach at all may be filled from the
        // older frame: there, the newer one has nothing to show yet. A pixel
        // that is covered but disagrees in colour is a surface that changed, so
        // the older picture would be a ghost carried over it.
        if (!best.visible && in_screen(previous_position) && all(abs(prediction) < 1)) {
            // A nearby foreground may already cover this position in the
            // newer image. The older background is usable if depth proves
            // the occlusion and the foreground's vector is within the image.
            float2 newer_position = history_velocity_valid != 0
                ? previous_position - predict(previous_position) : uv;
            if (in_screen(newer_position) && all(abs(velocity(newer_position)) < 1)) {
                float a = older_depth(previous_position);
                float b = newer_depth(newer_position);
                float signs = inverted_depth != 0 ? 1 : -1;
                if ((b - a) * signs > max(0.00002, 0.045 * max(abs(a), abs(b)))) {
                    return previous.SampleLevel(linear_sampler, previous_position, 0).rgb;
                }
            }
        }
        float2 here = best.visible ? best.newer : uv;
        return current.SampleLevel(linear_sampler, here, 0).rgb;
    }
    // The blend fades out with confidence instead of switching to a single
    // sample, which is what keeps dither and borderline reprojections from
    // flickering between two answers. At full confidence this is the crossfade
    // the vectors ask for, and the edge is filtered where it really falls
    // instead of being snapped to a whole texel, which is what shimmered.
    return lerp(blend.newer, blend.older, (1 - fraction) * blend.weight);
}

[RootSignature(RS)]
float4 ps(Vertex v) : SV_Target {
    float3 rgb = interpolate(v.uv);
    if (separate_hud != 0) {
        float4 hud = overlay.SampleLevel(linear_sampler, v.uv, 0);
        rgb = hud.rgb + rgb * (1 - saturate(hud.a));
    }
    return float4(rgb, 1);
}
