//! XIM on-the-spot composition for the X11 host.

use std::rc::Rc;

use x11rb::protocol::xproto::KeyPressEvent;
use x11rb::xcb_ffi::XCBConnection;
use xim::x11rb::{HasConnection, X11rbClient};
use xim::{AHashMap, Client, ClientError, ClientHandler};
use xim::{AttributeName, ForwardEventFlag, InputStyle, Point};

use crate::platform::InputEvent;

struct XcbConnectionRef(Rc<XCBConnection>);

impl HasConnection for XcbConnectionRef {
    type Connection = XCBConnection;

    fn conn(&self) -> &Self::Connection {
        &self.0
    }
}

type XimClient = X11rbClient<XcbConnectionRef>;

/// Convert XIM's character-indexed preedit caret to the UTF-8 byte caret the
/// shared input-event contract carries. Invalid carets clamp to the end.
pub fn preedit_event(text: &str, character_caret: i32) -> InputEvent {
    let caret = usize::try_from(character_caret.max(0)).ok().map(|caret| {
        if caret >= text.chars().count() {
            text.len()
        } else {
            text.char_indices()
                .nth(caret)
                .map_or(text.len(), |(byte, _)| byte)
        }
    });
    InputEvent::ImePreedit {
        text: text.to_owned(),
        caret,
    }
}

#[derive(Default)]
struct XimHandlerState {
    im_id: u16,
    ic_id: u16,
    connected: bool,
    window: u32,
    forwarded: Vec<KeyPressEvent>,
    input_events: Vec<InputEvent>,
}

struct XimHandler<'a> {
    state: &'a mut XimHandlerState,
}

impl ClientHandler<XimClient> for XimHandler<'_> {
    fn handle_connect(&mut self, client: &mut XimClient) -> Result<(), ClientError> {
        client.open("en_US")
    }

    fn handle_open(
        &mut self,
        client: &mut XimClient,
        input_method_id: u16,
    ) -> Result<(), ClientError> {
        self.state.im_id = input_method_id;
        client.get_im_values(input_method_id, &[AttributeName::QueryInputStyle])
    }

    fn handle_get_im_values(
        &mut self,
        client: &mut XimClient,
        input_method_id: u16,
        _attributes: AHashMap<AttributeName, Vec<u8>>,
    ) -> Result<(), ClientError> {
        let attrs = client
            .build_ic_attributes()
            .push(
                AttributeName::InputStyle,
                InputStyle::PREEDIT_CALLBACKS | InputStyle::STATUS_NOTHING,
            )
            .push(AttributeName::ClientWindow, self.state.window)
            .push(AttributeName::FocusWindow, self.state.window)
            .nested_list(AttributeName::PreeditAttributes, |builder| {
                builder.push(AttributeName::SpotLocation, Point { x: 0, y: 0 });
            })
            .build();
        client.create_ic(input_method_id, attrs)
    }

    fn handle_create_ic(
        &mut self,
        client: &mut XimClient,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.state.im_id = input_method_id;
        self.state.ic_id = input_context_id;
        self.state.connected = true;
        client.set_focus(input_method_id, input_context_id)
    }

    fn handle_commit(
        &mut self,
        _client: &mut XimClient,
        _input_method_id: u16,
        _input_context_id: u16,
        text: &str,
    ) -> Result<(), ClientError> {
        self.state.input_events.push(InputEvent::ImeCommit {
            text: text.to_owned(),
        });
        Ok(())
    }

    fn handle_forward_event(
        &mut self,
        _client: &mut XimClient,
        _input_method_id: u16,
        _input_context_id: u16,
        _flag: ForwardEventFlag,
        event: KeyPressEvent,
    ) -> Result<(), ClientError> {
        self.state.forwarded.push(event);
        Ok(())
    }

    fn handle_preedit_draw(
        &mut self,
        _client: &mut XimClient,
        _input_method_id: u16,
        _input_context_id: u16,
        caret: i32,
        _chg_first: i32,
        _chg_len: i32,
        _status: xim::PreeditDrawStatus,
        preedit_string: &str,
        _feedbacks: Vec<xim::Feedback>,
    ) -> Result<(), ClientError> {
        self.state
            .input_events
            .push(preedit_event(preedit_string, caret));
        Ok(())
    }

    fn handle_preedit_done(
        &mut self,
        _client: &mut XimClient,
        _input_method_id: u16,
        _input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.state.input_events.push(InputEvent::ImePreedit {
            text: String::new(),
            caret: None,
        });
        Ok(())
    }

    fn handle_disconnect(&mut self) {
        self.state.connected = false;
    }
}

pub struct X11Ime {
    client: XimClient,
    state: XimHandlerState,
}

impl core::fmt::Debug for X11Ime {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("X11Ime").finish_non_exhaustive()
    }
}

impl X11Ime {
    pub(crate) fn connect(
        conn: &Rc<XCBConnection>,
        screen_num: usize,
        window: u32,
    ) -> Result<Self, ClientError> {
        let client = XimClient::init(XcbConnectionRef(Rc::clone(conn)), screen_num, None)?;
        Ok(Self {
            client,
            state: XimHandlerState {
                window,
                ..XimHandlerState::default()
            },
        })
    }

    pub(crate) const fn connected(&self) -> bool {
        self.state.connected
    }

    pub(crate) fn filter_event(
        &mut self,
        event: &x11rb::protocol::Event,
    ) -> Result<bool, ClientError> {
        let mut handler = XimHandler {
            state: &mut self.state,
        };
        self.client.filter_event(event, &mut handler)
    }

    pub(crate) fn forward_key(&mut self, event: &KeyPressEvent) -> Result<(), ClientError> {
        if !self.state.connected {
            return Ok(());
        }
        self.client.forward_event(
            self.state.im_id,
            self.state.ic_id,
            ForwardEventFlag::empty(),
            event,
        )
    }

    pub(crate) fn take_forwarded(&mut self) -> Vec<KeyPressEvent> {
        std::mem::take(&mut self.state.forwarded)
    }

    pub(crate) fn take_input_events(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.state.input_events)
    }

    pub(crate) fn focus(&mut self, focused: bool) {
        if !self.state.connected {
            return;
        }
        let result = if focused {
            self.client.set_focus(self.state.im_id, self.state.ic_id)
        } else {
            self.client.unset_focus(self.state.im_id, self.state.ic_id)
        };
        if let Err(error) = result {
            tracing::warn!("hydrolysis x11: XIM focus update failed: {error}");
        }
    }

    pub(crate) fn set_spot(&mut self, x: i16, y: i16) {
        if !self.state.connected {
            return;
        }
        let attrs = self
            .client
            .build_ic_attributes()
            .nested_list(AttributeName::PreeditAttributes, |builder| {
                builder.push(AttributeName::SpotLocation, Point { x, y });
            })
            .build();
        if let Err(error) = self
            .client
            .set_ic_values(self.state.im_id, self.state.ic_id, attrs)
        {
            tracing::warn!("hydrolysis x11: XIM spot update failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::platform::InputEvent;

    #[test]
    fn xim_preedit_caret_is_converted_from_characters_to_utf8_bytes() {
        assert_eq!(
            super::preedit_event("hoàn", 4),
            InputEvent::ImePreedit {
                text: "hoàn".to_owned(),
                caret: Some(5),
            }
        );
        assert_eq!(
            super::preedit_event("你好", 1),
            InputEvent::ImePreedit {
                text: "你好".to_owned(),
                caret: Some(3),
            }
        );
    }

    #[derive(serde::Deserialize)]
    struct Fixture {
        final_text: String,
        #[serde(rename = "step")]
        steps: Vec<Step>,
    }

    #[derive(serde::Deserialize)]
    struct Step {
        #[serde(default)]
        events: Vec<Event>,
    }

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Event {
        Preedit { preedit: Preedit },
        Commit { commit: String },
        Other(serde::de::IgnoredAny),
    }

    #[derive(serde::Deserialize)]
    struct Preedit {
        text: String,
        caret: Option<usize>,
    }

    fn replay_xim_fixture(name: &str) {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ime/",).to_owned() + name;
        let fixture: Fixture =
            toml::from_str(&std::fs::read_to_string(path).expect("fixture must read"))
                .expect("fixture must parse");
        let mut committed = String::new();
        let mut preedits = 0usize;
        for step in fixture.steps {
            for event in step.events {
                match event {
                    Event::Commit { commit } => committed.push_str(&commit),
                    Event::Preedit { preedit } => {
                        preedits += 1;
                        let characters = preedit.caret.map_or(0, |byte| {
                            i32::try_from(
                                preedit.text[..byte.min(preedit.text.len())].chars().count(),
                            )
                            .unwrap_or(i32::MAX)
                        });
                        let event = super::preedit_event(&preedit.text, characters);
                        let InputEvent::ImePreedit { text, caret } = event else {
                            unreachable!()
                        };
                        assert_eq!(text, preedit.text);
                        if let Some(caret) = caret {
                            assert!(caret <= preedit.text.len());
                        }
                    }
                    Event::Other(_) => {}
                }
            }
        }
        assert!(preedits > 0);
        assert_eq!(committed, fixture.final_text);
    }

    #[test]
    fn xim_bridge_replays_ibus_pinyin_fixture() {
        replay_xim_fixture("linux-ibus-pinyin.toml");
    }

    #[test]
    fn xim_bridge_replays_ibus_telex_fixture() {
        replay_xim_fixture("linux-ibus-telex.toml");
    }
}
