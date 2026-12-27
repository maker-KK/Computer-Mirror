import MetalKit
import SwiftUI
import UIKit

private struct AspectUniforms {
    var scale: SIMD2<Float>
    var offset: SIMD2<Float>
}

struct MetalVideoContainer: View {
    let session: MirrorSessionController
    let ai: AiAgentController
    @Binding var trackpadMode: Bool
    @Binding var hapticsEnabled: Bool
    @Binding var cursorNormalized: CGPoint

    @State private var zoom: CGFloat = 1.0
    @State private var pan: CGSize = .zero
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        GeometryReader { geo in
            let viewSize = geo.size
            let streamSz = session.streamSize()

            ZStack {
                Color.black

                MetalVideoRepresentable(
                    session: session,
                    trackpadMode: $trackpadMode,
                    hapticsEnabled: $hapticsEnabled,
                    cursorNormalized: $cursorNormalized,
                    zoom: $zoom,
                    pan: $pan
                )

                // Virtual cursor dot in Trackpad mode
                if trackpadMode && session.telemetry.connected {
                    let pt = CoordinateMapper.viewPoint(
                        fromNormalized: cursorNormalized,
                        streamSize: streamSz,
                        viewSize: viewSize,
                        zoom: zoom,
                        pan: CGPoint(x: pan.width, y: pan.height)
                    )
                    Circle()
                        .fill(Color.white)
                        .frame(width: 11, height: 11)
                        .overlay(Circle().stroke(Color.black.opacity(0.85), lineWidth: 2))
                        .shadow(color: .black.opacity(0.45), radius: 2)
                        .position(pt)
                        .allowsHitTesting(false)
                }

                // AI target crosshair overlay
                if let target = ai.overlayTarget {
                    let pt = CoordinateMapper.viewPoint(
                        fromNormalized: target,
                        streamSize: streamSz,
                        viewSize: viewSize,
                        zoom: zoom,
                        pan: CGPoint(x: pan.width, y: pan.height)
                    )
                    VStack(spacing: 4) {
                        ZStack {
                            Circle()
                                .stroke(ai.overlayLabel == "STOP" ? Color.red : Color.cyan, lineWidth: 2.5)
                                .frame(width: 34, height: 34)
                            Circle()
                                .fill(ai.overlayLabel == "STOP" ? Color.red : Color.cyan)
                                .frame(width: 7, height: 7)
                        }
                        if let label = ai.overlayLabel, !label.isEmpty {
                            Text(label)
                                .font(.caption2.bold())
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(Color.black.opacity(0.75))
                                .foregroundStyle(.white)
                                .clipShape(Capsule())
                        }
                    }
                    .position(pt)
                    .allowsHitTesting(false)
                    .animation(reduceMotion ? nil : .easeOut(duration: 0.18), value: target)
                }

                if !session.telemetry.connected {
                    VStack(spacing: 12) {
                        if session.replacedByOtherDevice {
                            Image(systemName: "desktopcomputer.trianglebadge.exclamationmark")
                                .font(.title2)
                                .foregroundStyle(.orange)
                            Text(L10n.tr("Session paused: connected from another device", "다른 기기에서 연결되어 일시 중단되었습니다"))
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(.white)
                                .multilineTextAlignment(.center)
                            if let host = session.activeHost {
                                Button(L10n.tr("Reconnect", "다시 연결")) {
                                    session.connect(to: host)
                                }
                                .buttonStyle(.borderedProminent)
                                .tint(.cyan)
                                .foregroundStyle(.black)
                                .frame(minHeight: 40)
                            }
                        } else {
                            ProgressView()
                                .tint(.cyan)
                                .scaleEffect(1.2)
                            Text(session.telemetry.statusLine)
                                .font(.subheadline)
                                .foregroundStyle(.white.opacity(0.85))
                                .multilineTextAlignment(.center)
                            if let err = session.lastError {
                                Text(err)
                                    .font(.caption)
                                    .foregroundStyle(.red)
                                    .multilineTextAlignment(.center)
                                    .padding(.horizontal, 24)
                            }
                        }
                    }
                    .padding(20)
                    .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 16))
                }
            }
        }
    }
}

private struct MetalVideoRepresentable: UIViewRepresentable {
    let session: MirrorSessionController
    @Binding var trackpadMode: Bool
    @Binding var hapticsEnabled: Bool
    @Binding var cursorNormalized: CGPoint
    @Binding var zoom: CGFloat
    @Binding var pan: CGSize

    func makeCoordinator() -> Coordinator {
        Coordinator(parent: self)
    }

    func makeUIView(context: Context) -> MTKView {
        let view = MTKView()
        view.device = MTLCreateSystemDefaultDevice()
        view.colorPixelFormat = .bgra8Unorm
        view.framebufferOnly = true
        view.clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        view.preferredFramesPerSecond = 60
        view.isPaused = false
        view.enableSetNeedsDisplay = false
        view.isMultipleTouchEnabled = true
        view.delegate = context.coordinator

        context.coordinator.setupMetal(device: view.device)

        let tap1 = UITapGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleSingleTap(_:)))
        tap1.numberOfTapsRequired = 1
        tap1.numberOfTouchesRequired = 1
        view.addGestureRecognizer(tap1)

        let tap2 = UITapGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleTwoFingerTap(_:)))
        tap2.numberOfTapsRequired = 1
        tap2.numberOfTouchesRequired = 2
        view.addGestureRecognizer(tap2)

        let dblTap = UITapGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleDoubleTap(_:)))
        dblTap.numberOfTapsRequired = 2
        dblTap.numberOfTouchesRequired = 1
        view.addGestureRecognizer(dblTap)
        tap1.require(toFail: dblTap)

        let pan1 = UIPanGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleOneFingerPan(_:)))
        pan1.minimumNumberOfTouches = 1
        pan1.maximumNumberOfTouches = 1
        view.addGestureRecognizer(pan1)

        let pan2 = UIPanGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleTwoFingerScroll(_:)))
        pan2.minimumNumberOfTouches = 2
        pan2.maximumNumberOfTouches = 2
        view.addGestureRecognizer(pan2)

        let pinch = UIPinchGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handlePinch(_:)))
        view.addGestureRecognizer(pinch)

        let longPress = UILongPressGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleLongPress(_:)))
        longPress.minimumPressDuration = 0.42
        view.addGestureRecognizer(longPress)

        return view
    }

    func updateUIView(_ uiView: MTKView, context: Context) {
        context.coordinator.parent = self
    }

    final class Coordinator: NSObject, MTKViewDelegate {
        var parent: MetalVideoRepresentable
        private var commandQueue: MTLCommandQueue?
        private var pipelineState: MTLRenderPipelineState?
        private var textureCache: CVMetalTextureCache?
        private var lastPanPoint: CGPoint = .zero
        private var lastScrollY: CGFloat = 0
        private var startZoom: CGFloat = 1.0
        private var dragActive = false

        init(parent: MetalVideoRepresentable) {
            self.parent = parent
        }

        private static let metalShaderSource = """
        #include <metal_stdlib>
        using namespace metal;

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
        """

        func setupMetal(device: MTLDevice?) {
            guard let device else { return }
            commandQueue = device.makeCommandQueue()
            CVMetalTextureCacheCreate(kCFAllocatorDefault, nil, device, nil, &textureCache)

            guard let lib = device.makeDefaultLibrary() ?? (try? device.makeLibrary(source: Self.metalShaderSource, options: nil)),
                  let vfn = lib.makeFunction(name: "video_vertex_main"),
                  let ffn = lib.makeFunction(name: "video_fragment_main") else {
                return
            }
            let desc = MTLRenderPipelineDescriptor()
            desc.vertexFunction = vfn
            desc.fragmentFunction = ffn
            desc.colorAttachments[0].pixelFormat = .bgra8Unorm
            pipelineState = try? device.makeRenderPipelineState(descriptor: desc)
        }

        func mtkView(_ view: MTKView, drawableSizeWillChange size: CGSize) {}

        func draw(in view: MTKView) {
            guard let pb = parent.session.copyLatestPixelBuffer(),
                  let queue = commandQueue,
                  let pipe = pipelineState,
                  let cache = textureCache,
                  let rpd = view.currentRenderPassDescriptor,
                  let drawable = view.currentDrawable,
                  let cmd = queue.makeCommandBuffer(),
                  let enc = cmd.makeRenderCommandEncoder(descriptor: rpd) else {
                return
            }

            let texW = CVPixelBufferGetWidth(pb)
            let texH = CVPixelBufferGetHeight(pb)
            var cvTex: CVMetalTexture?
            let st = CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault,
                cache,
                pb,
                nil,
                .bgra8Unorm,
                texW,
                texH,
                0,
                &cvTex
            )
            guard st == kCVReturnSuccess,
                  let unwrapped = cvTex,
                  let metalTex = CVMetalTextureGetTexture(unwrapped) else {
                enc.endEncoding()
                return
            }

            let dw = max(Float(view.drawableSize.width), 1)
            let dh = max(Float(view.drawableSize.height), 1)
            let streamAspect = Float(texW) / max(Float(texH), 1)
            let viewAspect = dw / dh
            var baseScale = SIMD2<Float>(1, 1)
            if streamAspect > viewAspect {
                baseScale.y = viewAspect / streamAspect
            } else {
                baseScale.x = streamAspect / viewAspect
            }
            let z = Float(max(parent.zoom, 1.0))
            let ox = Float((parent.pan.width / max(view.bounds.width, 1)) * 2.0)
            let oy = Float((-parent.pan.height / max(view.bounds.height, 1)) * 2.0)
            var uniforms = AspectUniforms(scale: baseScale * z, offset: SIMD2<Float>(ox, oy))

            enc.setRenderPipelineState(pipe)
            enc.setVertexBytes(&uniforms, length: MemoryLayout<AspectUniforms>.stride, index: 0)
            enc.setFragmentTexture(metalTex, index: 0)
            enc.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
            enc.endEncoding()

            cmd.present(drawable)
            cmd.commit()
        }

        private func haptic(_ style: UIImpactFeedbackGenerator.FeedbackStyle = .light) {
            guard parent.hapticsEnabled else { return }
            UIImpactFeedbackGenerator(style: style).impactOccurred()
        }

        private func mapPoint(_ view: UIView, location: CGPoint) -> CGPoint {
            CoordinateMapper.normalizedPoint(
                in: location,
                streamSize: parent.session.streamSize(),
                viewSize: view.bounds.size,
                zoom: parent.zoom,
                pan: CGPoint(x: parent.pan.width, y: parent.pan.height)
            )
        }

        @objc func handleSingleTap(_ g: UITapGestureRecognizer) {
            guard let v = g.view else { return }
            let target: CGPoint
            if parent.trackpadMode {
                target = parent.cursorNormalized
            } else {
                target = mapPoint(v, location: g.location(in: v))
                parent.cursorNormalized = target
            }
            haptic(.light)
            DispatchQueue.global(qos: .userInteractive).async { [session = parent.session] in
                session.sendClick(normX: target.x, normY: target.y, button: 1, count: 1)
            }
        }

        @objc func handleDoubleTap(_ g: UITapGestureRecognizer) {
            guard let v = g.view else { return }
            let target: CGPoint
            if parent.trackpadMode {
                target = parent.cursorNormalized
            } else {
                target = mapPoint(v, location: g.location(in: v))
                parent.cursorNormalized = target
            }
            haptic(.medium)
            DispatchQueue.global(qos: .userInteractive).async { [session = parent.session] in
                session.sendClick(normX: target.x, normY: target.y, button: 1, count: 2)
            }
        }

        @objc func handleTwoFingerTap(_ g: UITapGestureRecognizer) {
            let target = parent.cursorNormalized
            haptic(.medium)
            DispatchQueue.global(qos: .userInteractive).async { [session = parent.session] in
                session.sendClick(normX: target.x, normY: target.y, button: 2, count: 1)
            }
        }

        @objc func handleOneFingerPan(_ g: UIPanGestureRecognizer) {
            guard let v = g.view else { return }
            if parent.trackpadMode {
                let pt = g.translation(in: v)
                if g.state == .began {
                    lastPanPoint = pt
                    return
                }
                let dx = (pt.x - lastPanPoint.x) / max(v.bounds.width, 1) * 1.35 / max(parent.zoom, 1)
                let dy = (pt.y - lastPanPoint.y) / max(v.bounds.height, 1) * 1.35 / max(parent.zoom, 1)
                lastPanPoint = pt
                let nx = min(max(parent.cursorNormalized.x + dx, 0), 1)
                let ny = min(max(parent.cursorNormalized.y + dy, 0), 1)
                parent.cursorNormalized = CGPoint(x: nx, y: ny)
                parent.session.sendMouse(normX: nx, normY: ny, buttons: dragActive ? 1 : 0)
            } else {
                let target = mapPoint(v, location: g.location(in: v))
                parent.cursorNormalized = target
                switch g.state {
                case .began:
                    parent.session.sendMouse(normX: target.x, normY: target.y, buttons: 1)
                case .changed:
                    parent.session.sendMouse(normX: target.x, normY: target.y, buttons: 1)
                default:
                    parent.session.sendMouse(normX: target.x, normY: target.y, buttons: 0)
                }
            }
        }

        @objc func handleTwoFingerScroll(_ g: UIPanGestureRecognizer) {
            guard let v = g.view else { return }
            let tr = g.translation(in: v)
            if g.state == .began {
                lastScrollY = tr.y
                return
            }
            let delta = (tr.y - lastScrollY) * 2.2
            lastScrollY = tr.y
            let wheel = Int16(max(min(delta.rounded(), 600), -600))
            if wheel != 0 {
                parent.session.sendMouse(
                    normX: parent.cursorNormalized.x,
                    normY: parent.cursorNormalized.y,
                    buttons: 0,
                    wheelV: wheel
                )
            }
        }

        @objc func handlePinch(_ g: UIPinchGestureRecognizer) {
            if g.state == .began {
                startZoom = parent.zoom
            }
            let next = min(max(startZoom * g.scale, 1.0), 4.0)
            parent.zoom = next
            if next <= 1.02 {
                parent.pan = .zero
            }
        }

        @objc func handleLongPress(_ g: UILongPressGestureRecognizer) {
            guard let v = g.view else { return }
            if parent.trackpadMode {
                switch g.state {
                case .began:
                    dragActive = true
                    haptic(.medium)
                    parent.session.sendMouse(normX: parent.cursorNormalized.x, normY: parent.cursorNormalized.y, buttons: 1)
                case .ended, .cancelled, .failed:
                    dragActive = false
                    parent.session.sendMouse(normX: parent.cursorNormalized.x, normY: parent.cursorNormalized.y, buttons: 0)
                default:
                    break
                }
            } else if g.state == .began {
                let target = mapPoint(v, location: g.location(in: v))
                parent.cursorNormalized = target
                haptic(.heavy)
                DispatchQueue.global(qos: .userInteractive).async { [session = parent.session] in
                    session.sendClick(normX: target.x, normY: target.y, button: 2, count: 1)
                }
            }
        }
    }
}
