export interface RoomRecording { recording_id: string; elapsed_ms: number }

export interface AppStatus { id: string; name: string; purpose: string }

export type SignalingMessage =
  | { type: 'join'; participant: string; room_id: string; display_name?: string; token?: string; protocol?: number }
  | { type: 'leave'; participant: string; room_id: string }
  | { type: 'ready'; room_id: string; initiator: boolean; peers: string[]; display_names?: Record<string, string>; protocol?: number }
  | { type: 'offer'; from: string; to: string | null; room_id: string; sdp: string }
  | { type: 'answer'; from: string; to: string; room_id: string; sdp: string }
  | { type: 'ice_candidate'; from: string; to: string; room_id: string; candidate: string; sdp_mid: string | null; sdp_mline_index: number | null }
  | { type: 'screen_share_started'; from: string; room_id: string; track_id: number }
  | { type: 'screen_share_stopped'; from: string; room_id: string; track_id: number }
  | { type: 'screen_share_routed'; from: string; mid: string; room_id: string }
  | { type: 'source_routed'; from: string; room_id: string; audio_mid: string; video_mid: string }
  | { type: 'mute_audio'; from: string; room_id: string }
  | { type: 'unmute_audio'; from: string; room_id: string }
  | { type: 'mute_video'; from: string; room_id: string }
  | { type: 'unmute_video'; from: string; room_id: string }
  | { type: 'video_subscription'; from: string; room_id: string; paused: string[] }
  | { type: 'video_config_changed'; from: string; room_id: string; width: number; height: number; fps: number }
  | { type: 'request_renegotiation'; room_id: string; needed_slots: number }
  | { type: 'request_keyframe'; from: string; target: string; room_id: string }
  | {
      type: 'room_status';
      room_id: string;
      participants: Array<{
        id: string;
        display_name?: string;
        audio_muted: boolean;
        video_muted: boolean;
        screen_sharing: boolean;
        e2ee?: boolean;
        role?: 'host' | 'member';
      }>;
      e2ee_required?: boolean;
      apps?: AppStatus[];
      recording?: RoomRecording;
    }
  | { type: 'start_recording'; from: string; room_id: string }
  | { type: 'stop_recording'; from: string; room_id: string }
  | { type: 'recording_started'; room_id: string; recording: RoomRecording }
  | { type: 'recording_stopped'; room_id: string; recording_id: string; reason: 'stopped' | 'room_closed' | 'failed' }
  | { type: 'app_attached'; room_id: string; app: AppStatus }
  | { type: 'app_detached'; room_id: string; app_id: string }
  | { type: 'e2ee_public_key'; from: string; room_id: string; public_key: string; identity_key?: string; signature?: string }
  | { type: 'e2ee_sender_key'; from: string; to: string; room_id: string; encrypted_key: string; key_id: number }
  | { type: 'e2ee_key_rotation'; from: string; room_id: string; key_id: number }
  | { type: 'chat_message'; from: string; room_id: string; display_name?: string; content: string; timestamp: number; encrypted?: boolean; key_id?: number }
  | { type: 'active_speaker'; room_id: string; speaker: string; level: number }
  | { type: 'bwe_update'; max_bitrate_bps: number }
  | { type: 'error'; code: number; message: string }
