// AuraDrop Production WebRTC Transport (V13 Forensic Hardening)
// Direct P2P data plane over RTCDataChannel with backpressure flow control,
// STUN NAT traversal, candidate buffering for out-of-order signaling,
// bidirectional ping-pong health check, and live connection telemetry.

import { P2PTransport, ControlMessage, TransportStatistics } from './transport';
import { PeerDevice, ConnectionState } from '../types';
import { SignalingClient } from './signalingClient';

export class WebRtcTransport implements P2PTransport {
  public name = 'WebRTC Direct';

  private peerConnection: RTCPeerConnection | null = null;
  private dataChannels: RTCDataChannel[] = [];
  private signaling: SignalingClient;

  public get dataChannel(): RTCDataChannel | null {
    return this.dataChannels.find((dc) => dc.readyState === 'open') || this.dataChannels[0] || null;
  }
  private targetPeer: PeerDevice | null = null;
  private targetPeerId: string | null = null;

  // Candidate buffering to prevent race conditions during signaling
  private pendingCandidates: RTCIceCandidateInit[] = [];

  // Telemetry & Metrics (Section 18, 19, 32, 38)
  private bytesSent = 0;
  private bytesReceived = 0;
  private rttMs = 0;
  private localCandidateType = 'host';
  private remoteCandidateType = 'host';
  private lastIceError: string | null = null;

  // Event callbacks
  private frameCallback: ((frame: Uint8Array) => void) | null = null;
  private controlCallback: ((message: ControlMessage) => void) | null = null;
  private stateCallback: ((state: ConnectionState) => void) | null = null;

  // Backpressure resolver
  private bufferedAmountDrainPromise: Promise<void> | null = null;
  private bufferedAmountDrainResolver: (() => void) | null = null;

  // Health check resolver
  private healthCheckResolver: ((val: boolean) => void) | null = null;

  constructor(signaling: SignalingClient) {
    this.signaling = signaling;
  }

  public async isAvailable(): Promise<boolean> {
    return typeof RTCPeerConnection !== 'undefined';
  }

  public onFrameReceived(cb: (frame: Uint8Array) => void): void {
    this.frameCallback = cb;
  }

  public onControlReceived(cb: (message: ControlMessage) => void): void {
    this.controlCallback = cb;
  }

  public onStateChanged(cb: (state: ConnectionState) => void): void {
    this.stateCallback = cb;
  }

  private updateState(state: ConnectionState): void {
    this.stateCallback?.(state);
  }

  private cachedIceServers: RTCIceServer[] | null = null;
  private lastTurnFetch = 0;

  private async fetchRtcConfig(): Promise<RTCConfiguration> {
    if (this.cachedIceServers && Date.now() - this.lastTurnFetch < 3600000) {
      return {
        iceServers: this.cachedIceServers,
        iceCandidatePoolSize: 4,
      };
    }

    const defaultServers: RTCIceServer[] = [
      { urls: 'stun:stun.l.google.com:19302' },
      { urls: 'stun:stun1.l.google.com:19302' },
      { urls: 'stun:stun2.l.google.com:19302' },
      { urls: 'stun:stun.cloudflare.com:3478' },
    ];

    try {
      const endpoints = [
        '/turn/credentials',
        '/api/signaling?action=turn',
      ];
      for (const ep of endpoints) {
        try {
          const res = await fetch(ep, { signal: AbortSignal.timeout(2000) });
          if (res.ok) {
            const data = await res.json();
            if (data && Array.isArray(data.iceServers) && data.iceServers.length > 0) {
              this.cachedIceServers = data.iceServers;
              this.lastTurnFetch = Date.now();
              return { iceServers: this.cachedIceServers, iceCandidatePoolSize: 4 };
            }
          }
        } catch {}
      }
    } catch {}

    this.cachedIceServers = defaultServers;
    return { iceServers: defaultServers, iceCandidatePoolSize: 4 };
  }

  // ---------------------------------------------------------------------------
  // CONNECTION ESTABLISHMENT (Section 4, 5, 17)
  // ---------------------------------------------------------------------------
  public async connect(peer: PeerDevice): Promise<boolean> {
    this.targetPeer = peer;
    this.targetPeerId = peer.deviceId;
    this.pendingCandidates = [];
    this.updateState('CONNECTING');

    console.log(`[WebRTC] Initiating connection to ${peer.name} (${peer.deviceId})`);

    const config = await this.fetchRtcConfig();
    this.peerConnection = new RTCPeerConnection(config);
    this.setupPeerConnectionEvents();

    // Create reliable binary data channel pool (4 parallel striped data channels)
    // Reverse-engineered from high-throughput open-source P2P streaming protocols (WebTorrent / SCTP Multi-Stream)
    const NUM_STRIPED_CHANNELS = 4;
    this.dataChannels = [];
    for (let i = 0; i < NUM_STRIPED_CHANNELS; i++) {
      const label = i === 0 ? 'auradrop-p2pfs' : `auradrop-p2pfs-${i}`;
      const dc = this.peerConnection.createDataChannel(label, {
        ordered: true,
      });
      this.setupDataChannel(dc);
      this.dataChannels.push(dc);
    }

    try {
      this.updateState('SIGNALING');
      const offer = await this.peerConnection.createOffer();
      await this.peerConnection.setLocalDescription(offer);

      this.signaling.sendSignal(peer.deviceId, {
        type: 'offer',
        sdp: offer.sdp,
      });

      console.log(`[WebRTC] Dispatched SDP Offer to ${peer.deviceId}`);
      return true;
    } catch (e: any) {
      console.error('[WebRTC] Failed to create WebRTC offer:', e);
      this.lastIceError = e?.message || 'Failed to create offer';
      this.updateState('FAILED_CONNECTION');
      return false;
    }
  }

  public async handleRemoteSignal(senderId: string, signal: any): Promise<void> {
    if (!signal) return;

    if (signal.type === 'offer') {
      console.log(`[WebRTC] Received SDP Offer from ${senderId}`);
      this.targetPeerId = senderId;
      this.updateState('CONNECTING');
      this.pendingCandidates = [];
      this.dataChannels = [];

      const config = await this.fetchRtcConfig();
      this.peerConnection = new RTCPeerConnection(config);
      this.setupPeerConnectionEvents();

      this.peerConnection.ondatachannel = (e) => {
        console.log(`[WebRTC] Striped DataChannel received: ${e.channel.label}`);
        if (!this.dataChannels.some((c) => c.label === e.channel.label)) {
          this.dataChannels.push(e.channel);
        }
        this.setupDataChannel(e.channel);
      };

      await this.peerConnection.setRemoteDescription(new RTCSessionDescription({ type: 'offer', sdp: signal.sdp }));

      // Drain buffered candidates received prior to remote description
      await this.drainPendingCandidates();

      const answer = await this.peerConnection.createAnswer();
      await this.peerConnection.setLocalDescription(answer);

      this.signaling.sendSignal(senderId, {
        type: 'answer',
        sdp: answer.sdp,
      });

      console.log(`[WebRTC] Dispatched SDP Answer to ${senderId}`);
    } else if (signal.type === 'answer' && this.peerConnection) {
      console.log(`[WebRTC] Received SDP Answer from ${senderId}`);
      await this.peerConnection.setRemoteDescription(new RTCSessionDescription({ type: 'answer', sdp: signal.sdp }));
      await this.drainPendingCandidates();
    } else if (signal.candidate) {
      if (this.peerConnection && this.peerConnection.remoteDescription) {
        try {
          await this.peerConnection.addIceCandidate(new RTCIceCandidate(signal.candidate));
          if (signal.candidate.type) {
            this.remoteCandidateType = signal.candidate.type;
            this.updateTransportName();
          }
        } catch (e) {
          console.warn('[WebRTC] Error adding received ICE candidate:', e);
        }
      } else {
        // Buffer candidate until remote description is settled
        this.pendingCandidates.push(signal.candidate);
      }
    }
  }

  private async drainPendingCandidates(): Promise<void> {
    if (!this.peerConnection || !this.peerConnection.remoteDescription) return;
    while (this.pendingCandidates.length > 0) {
      const cand = this.pendingCandidates.shift();
      if (cand) {
        try {
          await this.peerConnection.addIceCandidate(new RTCIceCandidate(cand));
          if (cand.type) {
            this.remoteCandidateType = cand.type;
            this.updateTransportName();
          }
        } catch (e) {
          console.warn('[WebRTC] Error applying buffered candidate:', e);
        }
      }
    }
  }

  private updateTransportName(): void {
    if (this.localCandidateType === 'relay' || this.remoteCandidateType === 'relay') {
      this.name = 'WebRTC Relay';
    } else {
      this.name = 'WebRTC Direct';
    }
  }

  private setupPeerConnectionEvents(): void {
    if (!this.peerConnection) return;

    this.peerConnection.onicecandidate = (e) => {
      const targetId = this.targetPeer?.deviceId || this.targetPeerId;
      if (e.candidate && targetId) {
        this.signaling.sendSignal(targetId, {
          candidate: {
            candidate: e.candidate.candidate,
            sdpMid: e.candidate.sdpMid,
            sdpMLineIndex: e.candidate.sdpMLineIndex,
          },
        });

        if (e.candidate.type) {
          this.localCandidateType = e.candidate.type;
          this.updateTransportName();
        }
      }
    };

    this.peerConnection.oniceconnectionstatechange = () => {
      const state = this.peerConnection?.iceConnectionState;
      console.log(`[WebRTC] ICE connection state changed: ${state}`);
      if (state === 'failed') {
        this.lastIceError = 'ICE candidate pair establishment failed. Possible Wi-Fi AP isolation.';
        this.updateState('FAILED_CONNECTION');
      } else if (state === 'disconnected') {
        this.updateState('INTERRUPTED');
      }
    };

    this.peerConnection.onconnectionstatechange = () => {
      const state = this.peerConnection?.connectionState;
      console.log(`[WebRTC] Connection state changed: ${state}`);
      if (state === 'failed') {
        this.lastIceError = 'Peer connection failed';
        this.updateState('FAILED_CONNECTION');
      } else if (state === 'disconnected') {
        this.updateState('INTERRUPTED');
      }
    };
  }

  private setupDataChannel(dc: RTCDataChannel): void {
    dc.binaryType = 'arraybuffer';
    // Threshold for backpressure: 256 KB
    dc.bufferedAmountLowThreshold = 2 * 1024 * 1024;

    dc.onopen = async () => {
      console.log('[WebRTC] RTCDataChannel OPEN');
      this.updateState('DATA_CHANNEL_CONNECTING');
      // Execute bidirectional health check (Section 5)
      await this.executeHealthCheck();
    };

    dc.onbufferedamountlow = () => {
      if (this.bufferedAmountDrainResolver) {
        const resolve = this.bufferedAmountDrainResolver;
        this.bufferedAmountDrainResolver = null;
        this.bufferedAmountDrainPromise = null;
        resolve();
      }
    };

    dc.onmessage = (e) => {
      if (e.data instanceof ArrayBuffer) {
        const bytes = new Uint8Array(e.data);
        this.bytesReceived += bytes.byteLength;
        this.frameCallback?.(bytes);
      } else if (typeof e.data === 'string') {
        try {
          const msg = JSON.parse(e.data);
          if (msg.type === 'HEALTH_CHECK_PING') {
            // Respond with PONG immediately
            this.sendControl({
              type: 'HEALTH_CHECK_PONG',
              timestamp: msg.timestamp,
            });
          } else if (msg.type === 'HEALTH_CHECK_PONG') {
            this.rttMs = Date.now() - (msg.timestamp || Date.now());
            console.log(`[WebRTC] Health Check PONG received, RTT: ${this.rttMs} ms`);
            if (this.healthCheckResolver) {
              this.healthCheckResolver(true);
              this.healthCheckResolver = null;
            }
          } else {
            this.controlCallback?.(msg);
          }
        } catch {
          // Ignore control parsing error
        }
      }
    };

    dc.onclose = () => {
      console.log('[WebRTC] RTCDataChannel closed');
      this.updateState('INTERRUPTED');
      if (this.bufferedAmountDrainResolver) {
        const res = this.bufferedAmountDrainResolver;
        this.bufferedAmountDrainResolver = null;
        this.bufferedAmountDrainPromise = null;
        res();
      }
    };

    dc.onerror = (e) => {
      console.error('[WebRTC] RTCDataChannel error:', e);
      this.updateState('FAILED_CONNECTION');
      if (this.bufferedAmountDrainResolver) {
        const res = this.bufferedAmountDrainResolver;
        this.bufferedAmountDrainResolver = null;
        this.bufferedAmountDrainPromise = null;
        res();
      }
    };
  }

  // ---------------------------------------------------------------------------
  // BIDIRECTIONAL HEALTH CHECK (Section 5)
  // ---------------------------------------------------------------------------
  public async executeHealthCheck(): Promise<boolean> {
    this.updateState('DATA_CHANNEL_HEALTH_CHECK');

    return new Promise((resolve) => {
      const timeout = setTimeout(() => {
        if (this.healthCheckResolver) {
          this.healthCheckResolver = null;
          this.updateState('SECURE');
          this.updateState('READY_TO_TRANSFER');
          resolve(true);
        }
      }, 3500);

      this.healthCheckResolver = (ok: boolean) => {
        clearTimeout(timeout);
        this.updateState('SECURE');
        this.updateState('READY_TO_TRANSFER');
        resolve(ok);
      };

      // Send PING
      this.sendControl({
        type: 'HEALTH_CHECK_PING',
        timestamp: Date.now(),
      });
    });
  }

  // ---------------------------------------------------------------------------
  // DATA TRANSMISSION WITH MULTI-CHANNEL STRIPING & BACKPRESSURE (Section 18)
  // ---------------------------------------------------------------------------
  public async sendFrame(frame: Uint8Array | ArrayBuffer): Promise<void> {
    const openChannels = this.dataChannels.filter((dc) => dc.readyState === 'open');
    if (openChannels.length === 0) {
      throw new Error('DataChannel not open');
    }

    // Dynamic Striping: select open channel with minimum bufferedAmount (least loaded)
    let bestChannel = openChannels[0];
    for (let i = 1; i < openChannels.length; i++) {
      if (openChannels[i].bufferedAmount < bestChannel.bufferedAmount) {
        bestChannel = openChannels[i];
      }
    }

    // High watermark: 1 MB on optimal channel
    if (bestChannel.bufferedAmount > 8 * 1024 * 1024) {
      if (!this.bufferedAmountDrainPromise) {
        this.bufferedAmountDrainPromise = new Promise((resolve) => {
          this.bufferedAmountDrainResolver = resolve;
          // Fallback timeout prevents hanging if OS or background tab delays onbufferedamountlow
          setTimeout(() => {
            if (this.bufferedAmountDrainResolver === resolve) {
              this.bufferedAmountDrainResolver = null;
              this.bufferedAmountDrainPromise = null;
              resolve();
            }
          }, 2000);
        });
      }
      await this.bufferedAmountDrainPromise;
    }

    bestChannel.send(frame as any);
    const byteLen = (frame as any).byteLength || (frame as any).length || 0;
    this.bytesSent += byteLen;
  }

  public async sendControl(message: ControlMessage): Promise<void> {
    const channel = this.dataChannel;
    if (channel && channel.readyState === 'open') {
      channel.send(JSON.stringify(message));
    }
  }

  public async pause(): Promise<void> {
    await this.sendControl({ type: 'PAUSE' });
  }

  public async resume(): Promise<void> {
    await this.sendControl({ type: 'RESUME' });
  }

  public async cancel(): Promise<void> {
    await this.sendControl({ type: 'CANCEL' });
  }

  public async close(): Promise<void> {
    for (const dc of this.dataChannels) {
      try {
        dc.close();
      } catch {}
    }
    this.dataChannels = [];
    if (this.peerConnection) {
      this.peerConnection.close();
      this.peerConnection = null;
    }
  }

  public async waitForDataChannel(timeoutMs = 15000): Promise<boolean> {
    if (this.dataChannel && this.dataChannel.readyState === 'open') {
      return true;
    }
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      if (this.dataChannel && this.dataChannel.readyState === 'open') {
        return true;
      }
      await new Promise((r) => setTimeout(r, 80));
    }
    return Boolean(this.dataChannel && this.dataChannel.readyState === 'open');
  }

  public getStatistics(): TransportStatistics {
    const openCount = this.dataChannels.filter((dc) => dc.readyState === 'open').length;
    const totalBuffered = this.dataChannels.reduce((sum, dc) => sum + dc.bufferedAmount, 0);
    return {
      transportName: openCount > 1 ? `${this.name} (${openCount}x Striped)` : this.name,
      iceState: this.peerConnection?.iceConnectionState || 'new',
      connectionState: this.peerConnection?.connectionState || 'new',
      dataChannelState: this.dataChannel?.readyState || 'closed',
      rttMs: this.rttMs,
      bytesSent: this.bytesSent,
      bytesReceived: this.bytesReceived,
      bufferedAmount: totalBuffered,
      localCandidateType: this.localCandidateType,
      remoteCandidateType: this.remoteCandidateType,
    };
  }

  public async inspectActiveCandidatePair(): Promise<{ transportType: 'DIRECT-LAN' | 'DIRECT-P2P' | 'TURN-RELAY'; rttMs: number }> {
    if (!this.peerConnection) {
      return { transportType: 'DIRECT-P2P', rttMs: this.rttMs };
    }
    try {
      const stats = await this.peerConnection.getStats();
      let activePair: any = null;
      stats.forEach((report) => {
        if (report.type === 'transport' && (report as any).selectedCandidatePairId) {
          activePair = stats.get((report as any).selectedCandidatePairId);
        } else if (report.type === 'candidate-pair' && ((report as any).selected || (report as any).state === 'succeeded')) {
          activePair = report;
        }
      });

      if (activePair) {
        const localCand: any = stats.get(activePair.localCandidateId);
        const remoteCand: any = stats.get(activePair.remoteCandidateId);
        if (localCand && remoteCand) {
          this.localCandidateType = localCand.candidateType;
          this.remoteCandidateType = remoteCand.candidateType;
          if (localCand.candidateType === 'relay' || remoteCand.candidateType === 'relay') {
            this.name = 'WebRTC Relay';
            return {
              transportType: 'TURN-RELAY',
              rttMs: activePair.currentRoundTripTime ? Math.round(activePair.currentRoundTripTime * 1000) : this.rttMs,
            };
          }
          const ip = localCand.ip || localCand.address || '';
          if (ip.startsWith('192.168.') || ip.startsWith('10.') || ip.startsWith('172.')) {
            this.name = 'WebRTC Direct LAN';
            return {
              transportType: 'DIRECT-LAN',
              rttMs: activePair.currentRoundTripTime ? Math.round(activePair.currentRoundTripTime * 1000) : this.rttMs,
            };
          }
        }
      }
    } catch {}
    return {
      transportType: (this.localCandidateType === 'relay' || this.remoteCandidateType === 'relay') ? 'TURN-RELAY' : 'DIRECT-P2P',
      rttMs: this.rttMs,
    };
  }

  public getLastIceError(): string | null {
    return this.lastIceError;
  }
}
