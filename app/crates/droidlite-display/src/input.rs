#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchAction {
    Down = 0,
    Up = 1,
    Move = 2,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    Touch {
        action: TouchAction,
        x: u32,
        y: u32,
        width: u16,
        height: u16,
    },
    Keycode {
        keycode: u32,
        down: bool,
    },
    Scroll {
        x: u32,
        y: u32,
        width: u16,
        height: u16,
        dx: i16,
        dy: i16,
    },
    SetClipboard {
        text: String,
        paste: bool,
    },
    Rotate,
}

pub const MSG_TOUCH: u8 = 0;
pub const MSG_KEYCODE: u8 = 1;
pub const MSG_SCROLL: u8 = 2;
pub const MSG_SET_CLIPBOARD: u8 = 3;
pub const MSG_ROTATE: u8 = 4;

pub fn encode_control_message(msg: &ControlMessage) -> Vec<u8> {
    let mut out = Vec::new();
    match msg {
        ControlMessage::Touch {
            action,
            x,
            y,
            width,
            height,
        } => {
            out.push(MSG_TOUCH);
            out.push(*action as u8);
            out.extend_from_slice(&x.to_be_bytes());
            out.extend_from_slice(&y.to_be_bytes());
            out.extend_from_slice(&width.to_be_bytes());
            out.extend_from_slice(&height.to_be_bytes());
        }
        ControlMessage::Keycode { keycode, down } => {
            out.push(MSG_KEYCODE);
            out.push(u8::from(*down));
            out.extend_from_slice(&keycode.to_be_bytes());
        }
        ControlMessage::Scroll {
            x,
            y,
            width,
            height,
            dx,
            dy,
        } => {
            out.push(MSG_SCROLL);
            out.extend_from_slice(&x.to_be_bytes());
            out.extend_from_slice(&y.to_be_bytes());
            out.extend_from_slice(&width.to_be_bytes());
            out.extend_from_slice(&height.to_be_bytes());
            out.extend_from_slice(&dx.to_be_bytes());
            out.extend_from_slice(&dy.to_be_bytes());
        }
        ControlMessage::SetClipboard { text, paste } => {
            let bytes = text.as_bytes();
            let len = bytes.len() as u32;
            out.push(MSG_SET_CLIPBOARD);
            out.push(u8::from(*paste));
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(bytes);
        }
        ControlMessage::Rotate => {
            out.push(MSG_ROTATE);
        }
    }
    out
}

// Wire format matching scrcpy-server v2.x control socket protocol.
const SCRCPY_V2_TYPE_KEYCODE: u8 = 0;
const SCRCPY_V2_TYPE_TEXT: u8 = 1;
const SCRCPY_V2_TYPE_TOUCH: u8 = 2;
const SCRCPY_V2_TYPE_SCROLL: u8 = 3;
const SCRCPY_V2_TYPE_SET_CLIPBOARD: u8 = 9;
const SCRCPY_V2_TYPE_ROTATE: u8 = 11;
const SCRCPY_POINTER_ID_MOUSE: u64 = u64::MAX - 1;

pub fn encode_scrcpy_v2_control(msg: &ControlMessage) -> Vec<u8> {
    let mut out = Vec::new();
    match msg {
        ControlMessage::Keycode { keycode, down } => {
            out.push(SCRCPY_V2_TYPE_KEYCODE);
            out.push(if *down { 0 } else { 1 }); // AKEY_EVENT_ACTION_DOWN / UP
            out.extend_from_slice(&keycode.to_be_bytes());
            out.extend_from_slice(&0u32.to_be_bytes()); // repeat
            out.extend_from_slice(&0u32.to_be_bytes()); // metastate
        }
        ControlMessage::Touch {
            action,
            x,
            y,
            width,
            height,
        } => {
            let (pressure, buttons) = match action {
                TouchAction::Down | TouchAction::Move => (0xFFFFu16, 1u32),
                TouchAction::Up => (0u16, 0u32),
            };
            out.push(SCRCPY_V2_TYPE_TOUCH);
            out.push(*action as u8);
            out.extend_from_slice(&SCRCPY_POINTER_ID_MOUSE.to_be_bytes());
            out.extend_from_slice(&(*x as i32).to_be_bytes());
            out.extend_from_slice(&(*y as i32).to_be_bytes());
            out.extend_from_slice(&width.to_be_bytes());
            out.extend_from_slice(&height.to_be_bytes());
            out.extend_from_slice(&pressure.to_be_bytes());
            out.extend_from_slice(&1u32.to_be_bytes()); // action_button = primary
            out.extend_from_slice(&buttons.to_be_bytes());
        }
        ControlMessage::Scroll {
            x,
            y,
            width,
            height,
            dx,
            dy,
        } => {
            out.push(SCRCPY_V2_TYPE_SCROLL);
            out.extend_from_slice(&(*x as i32).to_be_bytes());
            out.extend_from_slice(&(*y as i32).to_be_bytes());
            out.extend_from_slice(&width.to_be_bytes());
            out.extend_from_slice(&height.to_be_bytes());
            out.extend_from_slice(&dx.to_be_bytes());
            out.extend_from_slice(&dy.to_be_bytes());
            out.extend_from_slice(&0u32.to_be_bytes()); // buttons
        }
        ControlMessage::SetClipboard { text, paste } => {
            let bytes = text.as_bytes();
            out.push(SCRCPY_V2_TYPE_SET_CLIPBOARD);
            out.extend_from_slice(&1u64.to_be_bytes()); // sequence
            out.push(u8::from(*paste));
            out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            out.extend_from_slice(bytes);
        }
        ControlMessage::Rotate => {
            out.push(SCRCPY_V2_TYPE_ROTATE);
        }
    }
    out
}

pub fn encode_scrcpy_v2_text(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(5 + bytes.len());
    out.push(SCRCPY_V2_TYPE_TEXT);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}
