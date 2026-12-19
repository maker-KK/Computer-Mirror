#include <metal_stdlib>
using namespace metal;

struct VideoVertexIn {
    float2 position [[attribute(0)]];
    float2 texCoord [[attribute(1)]];
};

struct VideoVertexOut {
    float4 position [[position]];
    float2 texCoord;
};

struct AspectUniforms {
    float2 scale;
    float2 offset;
};

vertex VideoVertexOut video_vertex_main(
    uint vertexID [[vertex_id]],
    constant AspectUniforms &uniforms [[buffer(0)]]
) {
    const float2 positions[4] = {
        float2(-1.0, -1.0),
        float2( 1.0, -1.0),
        float2(-1.0,  1.0),
        float2( 1.0,  1.0)
    };
    const float2 uvs[4] = {
        float2(0.0, 1.0),
        float2(1.0, 1.0),
        float2(0.0, 0.0),
        float2(1.0, 0.0)
    };
    VideoVertexOut out;
    float2 p = positions[vertexID] * uniforms.scale + uniforms.offset;
    out.position = float4(p, 0.0, 1.0);
    out.texCoord = uvs[vertexID];
    return out;
}

fragment float4 video_fragment_main(
    VideoVertexOut in [[stage_in]],
    texture2d<float, access::sample> videoTex [[texture(0)]]
) {
    constexpr sampler texSampler(mag_filter::linear, min_filter::linear, address::clamp_to_edge);
    return videoTex.sample(texSampler, in.texCoord);
}
