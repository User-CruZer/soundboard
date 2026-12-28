//! The words of the bottom line: what friends and viewers can hear, and what is in the way.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MicFact {
    #[default]
    Fine,
    /// The chosen mic is gone, and this one stands in for it.
    FellBackTo(String),
    Blocked,
    Missing,
}

/// Who records from the cable's other end.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Listening {
    /// Nobody ever has.
    #[default]
    NotYet,
    /// Somebody has, but not now.
    Nobody,
    /// The names of the apps, at least one.
    By(Vec<String>),
}

/// What the line is made from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// Voice gets into the cable.
    pub voice_flowing: bool,
    pub cable: bool,
    /// What Windows calls the end of the cable that apps record from.
    pub cable_name: Option<String>,
    /// It's there, but takes no sound.
    pub cable_stuck: bool,
    /// Windows' own output is the cable.
    pub windows_plays_into_cable: bool,
    pub mic: MicFact,
    pub listening: Listening,
    pub muted_here: bool,
    /// Windows itself has muted the mic in use.
    pub muted_in_windows: bool,
    pub mic_slider_at_0: bool,
    /// The headphones, when Windows' main output is another device.
    pub other_output: Option<String>,
    pub numpad_keys_dead: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dot {
    Green,
    Amber,
    Red,
    Grey,
}

/// Where a line can take the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkTo {
    Setup,
    Settings,
    /// Windows' own, not the soundboard's.
    SoundSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusLine {
    pub dot: Dot,
    pub text: String,
    pub link: Option<LinkTo>,
    /// Shown on the right.
    pub warning: Option<String>,
}

/// The apps as the line names them, and whether that is only one.
pub(crate) fn named(apps: &[String]) -> Option<(String, bool)> {
    match apps {
        [] => None,
        [one] => Some((one.clone(), true)),
        [one, other] => Some((format!("{one} and {other}"), false)),
        [one, others @ ..] => Some((format!("{one} and {} other apps", others.len()), false)),
    }
}

/// The cable's name without what stands in brackets.
pub(crate) fn short_name(cable: Option<&str>) -> &str {
    // The name may have brackets of its own, so only the last ones go.
    let name = cable.map(|name| name.rsplit_once(" (").map_or(name, |(name, _)| name));
    name.filter(|name| !name.is_empty())
        .unwrap_or("CABLE Output")
}

/// The first thing that is true of these wins, for the line and for the warning.
pub fn status_line(facts: &Facts) -> StatusLine {
    use Dot::{Amber, Green, Grey, Red};

    let apps = match &facts.listening {
        Listening::By(apps) => named(apps),
        _ => None,
    };
    let (dot, text, link) = if !facts.cable {
        let text = "Friends can't hear sounds yet. The cable isn't installed.";
        (Amber, text.into(), Some(LinkTo::Setup))
    } else if facts.mic == MicFact::Blocked {
        let text = "Windows is blocking your mic. Turn on microphone access for desktop apps in \
                    Windows' privacy settings.";
        (Red, text.into(), None)
    } else if facts.mic == MicFact::Missing {
        let text = "No working mic found. Plug one in or pick another in Settings.";
        (Red, text.into(), Some(LinkTo::Settings))
    } else if facts.cable_stuck {
        let text = "Friends can't hear you or your sounds right now. The cable doesn't work. \
                    Restarting the PC usually helps.";
        (Red, text.into(), None)
    } else if facts.muted_here {
        let text = match apps {
            Some((apps, is_one)) => {
                let hear = if is_one { "hears" } else { "hear" };
                format!("Your mic is muted for friends. {apps} still {hear} your sounds.")
            }
            None => "Your mic is muted for friends.".into(),
        };
        (Red, text, None)
    } else if facts.muted_in_windows {
        let text = "Your mic is muted in Windows, so friends can't hear you. Unmute it in \
                    Windows' sound settings.";
        (Red, text.into(), Some(LinkTo::SoundSettings))
    } else if facts.mic_slider_at_0 {
        let text = "Your Mic slider is at 0%, so friends can't hear you.";
        (Red, text.into(), None)
    } else if let Some((apps, is_one)) = apps {
        let hear = if is_one { "hears" } else { "hear" };
        (Green, format!("{apps} {hear} your voice and sounds."), None)
    } else if facts.listening == Listening::NotYet {
        let cable = short_name(facts.cable_name.as_deref());
        let text = format!("Pick {cable} as the mic in Discord or your game.");
        (Amber, text, Some(LinkTo::Setup))
    } else {
        (Grey, "Ready. No app is listening right now.".into(), None)
    };

    let warning = match (&facts.mic, &facts.other_output) {
        _ if facts.windows_plays_into_cable => Some(
            "Windows plays into the cable, so friends hear everything on this PC. Pick your \
             headphones in Windows' sound settings."
                .into(),
        ),
        (MicFact::FellBackTo(name), _) => Some(format!("Your mic is gone. Using {name}.")),
        (_, Some(name)) => Some(format!(
            "Your stream may be recording a different device than {name}, so viewers could miss \
             the sounds."
        )),
        _ if facts.numpad_keys_dead => {
            Some("Num Lock is off, so your numpad hotkeys won't work.".into())
        }
        _ => None,
    };

    StatusLine {
        dot,
        text,
        link,
        warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn by(names: &[&str]) -> Listening {
        Listening::By(names.iter().map(|name| name.to_string()).collect())
    }

    /// Everything works.
    fn fine() -> Facts {
        Facts {
            voice_flowing: true,
            cable: true,
            cable_name: Some("CABLE Output (VB-Audio Virtual Cable)".into()),
            cable_stuck: false,
            windows_plays_into_cable: false,
            mic: MicFact::Fine,
            listening: by(&["Discord"]),
            muted_here: false,
            muted_in_windows: false,
            mic_slider_at_0: false,
            other_output: None,
            numpad_keys_dead: false,
        }
    }

    fn with(change: impl FnOnce(&mut Facts)) -> Facts {
        let mut facts = fine();
        change(&mut facts);
        facts
    }

    /// What goes in, and the dot, text, link and warning that come out.
    type Row = (
        Facts,
        Dot,
        &'static str,
        Option<LinkTo>,
        Option<&'static str>,
    );

    #[test]
    fn every_row_and_every_warning_has_its_words() {
        use Dot::{Amber, Green, Grey, Red};
        let voice = "Discord hears your voice and sounds.";
        #[rustfmt::skip]
        let rows: Vec<Row> = vec![
            (with(|f| f.cable = false), Amber,
                "Friends can't hear sounds yet. The cable isn't installed.", Some(LinkTo::Setup), None),
            (with(|f| f.mic = MicFact::Blocked), Red,
                "Windows is blocking your mic. Turn on microphone access for desktop apps in Windows' privacy settings.", None, None),
            (with(|f| f.mic = MicFact::Missing), Red,
                "No working mic found. Plug one in or pick another in Settings.", Some(LinkTo::Settings), None),
            (with(|f| f.cable_stuck = true), Red,
                "Friends can't hear you or your sounds right now. The cable doesn't work. Restarting the PC usually helps.", None, None),
            (with(|f| f.muted_here = true), Red,
                "Your mic is muted for friends. Discord still hears your sounds.", None, None),
            (with(|f| (f.muted_here, f.listening) = (true, by(&["Discord", "PUBG"]))), Red,
                "Your mic is muted for friends. Discord and PUBG still hear your sounds.", None, None),
            (with(|f| (f.muted_here, f.listening) = (true, by(&["Discord", "PUBG", "OBS"]))), Red,
                "Your mic is muted for friends. Discord and 2 other apps still hear your sounds.", None, None),
            (with(|f| (f.muted_here, f.listening) = (true, Listening::Nobody)), Red,
                "Your mic is muted for friends.", None, None),
            (with(|f| (f.muted_here, f.listening) = (true, Listening::NotYet)), Red,
                "Your mic is muted for friends.", None, None),
            (with(|f| f.muted_in_windows = true), Red,
                "Your mic is muted in Windows, so friends can't hear you. Unmute it in Windows' sound settings.", Some(LinkTo::SoundSettings), None),
            (with(|f| f.mic_slider_at_0 = true), Red,
                "Your Mic slider is at 0%, so friends can't hear you.", None, None),
            (with(|f| f.listening = Listening::NotYet), Amber,
                "Pick CABLE Output as the mic in Discord or your game.", Some(LinkTo::Setup), None),
            (with(|f| {
                    f.listening = Listening::NotYet;
                    f.cable_name = Some("Soundboard mic (2- VB-Audio Virtual Cable)".into());
                }), Amber,
                "Pick Soundboard mic as the mic in Discord or your game.", Some(LinkTo::Setup), None),
            (with(|f| {
                    f.listening = Listening::NotYet;
                    f.cable_name = Some("Mic (friends) (VB-Audio Virtual Cable)".into());
                }), Amber,
                "Pick Mic (friends) as the mic in Discord or your game.", Some(LinkTo::Setup), None),
            (with(|f| (f.listening, f.cable_name) = (Listening::NotYet, None)), Amber,
                "Pick CABLE Output as the mic in Discord or your game.", Some(LinkTo::Setup), None),
            (with(|f| f.listening = Listening::Nobody), Grey,
                "Ready. No app is listening right now.", None, None),
            (fine(), Green, voice, None, None),
            (with(|f| f.listening = by(&["Discord", "PUBG"])), Green,
                "Discord and PUBG hear your voice and sounds.", None, None),
            (with(|f| f.listening = by(&["Discord", "PUBG", "OBS"])), Green,
                "Discord and 2 other apps hear your voice and sounds.", None, None),
            (with(|f| f.mic = MicFact::FellBackTo("Webcam".into())), Green, voice, None,
                Some("Your mic is gone. Using Webcam.")),
            (with(|f| f.windows_plays_into_cable = true), Green, voice, None,
                Some("Windows plays into the cable, so friends hear everything on this PC. Pick your headphones in Windows' sound settings.")),
            (with(|f| f.other_output = Some("Headphones".into())), Green, voice, None,
                Some("Your stream may be recording a different device than Headphones, so viewers could miss the sounds.")),
            (with(|f| f.numpad_keys_dead = true), Green, voice, None,
                Some("Num Lock is off, so your numpad hotkeys won't work.")),
        ];
        for (facts, dot, text, link, warning) in rows {
            let expected = StatusLine {
                dot,
                text: text.into(),
                link,
                warning: warning.map(String::from),
            };
            assert_eq!(status_line(&facts), expected, "{facts:?}");
            // The icon's tip says it too. It has room for 127, and starts with "Soundboard".
            assert!("Soundboard\n".len() + text.len() <= 127, "{text}");
        }
    }

    #[test]
    fn the_first_that_fits_wins() {
        let all = Facts {
            voice_flowing: false,
            cable: false,
            cable_name: None,
            cable_stuck: true,
            windows_plays_into_cable: true,
            mic: MicFact::Blocked,
            listening: Listening::NotYet,
            muted_here: true,
            muted_in_windows: true,
            mic_slider_at_0: true,
            other_output: Some("Headphones".into()),
            numpad_keys_dead: true,
        };
        assert!(status_line(&all).text.contains("cable isn't installed"));
        // Nobody hears anything from a mic that is gone, whatever the cable does.
        let no_mic = with(|f| (f.mic, f.cable_stuck) = (MicFact::Missing, true));
        assert!(status_line(&no_mic).text.starts_with("No working mic"));
        // With a dead cable it doesn't matter who listens.
        for listening in [Listening::NotYet, by(&["Discord"])] {
            let dead = with(|f| (f.listening, f.cable_stuck) = (listening, true));
            let line = status_line(&dead);
            assert!(line.dot == Dot::Red && line.text.contains("The cable doesn't work"));
        }
        // Whoever mutes it here has just done that, so it goes before what else keeps it silent.
        let mut silent = with(|f| {
            f.muted_here = true;
            f.muted_in_windows = true;
            f.mic_slider_at_0 = true;
            f.mic = MicFact::FellBackTo("Webcam".into());
        });
        let line = status_line(&silent);
        assert!(line.text.starts_with("Your mic is muted for friends. "));
        silent.muted_here = false;
        let line = status_line(&silent);
        assert!(line.text.starts_with("Your mic is muted in Windows"));
        // Which mic that is stands beside it.
        assert_eq!(
            line.warning.as_deref(),
            Some("Your mic is gone. Using Webcam.")
        );
        silent.muted_in_windows = false;
        let line = status_line(&silent);
        assert!(line.text.starts_with("Your Mic slider is at 0%"));
        // Nobody hears it, whoever listens.
        silent.listening = Listening::NotYet;
        assert_eq!(status_line(&silent), line);
        let mut warnings = with(|f| {
            f.windows_plays_into_cable = true;
            f.mic = MicFact::FellBackTo("Webcam".into());
            f.other_output = Some("Headphones".into());
            f.numpad_keys_dead = true;
        });
        let warning = status_line(&warnings).warning.unwrap();
        assert!(warning.starts_with("Windows plays into the cable"));
        warnings.windows_plays_into_cable = false;
        let warning = status_line(&warnings).warning.unwrap();
        assert!(warning.starts_with("Your mic is gone"));
    }
}
