//! Keys that arrive faster than the shell can take them.

use super::{
    ANSWER_MAX, ANSWER_MIN, COMMANDS_MAX, Keys, PILE_MAX, Printed, is_one_key,
    tests::{AT_ONCE, EDITS, Terminal, Written},
};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

/// What a terminal gets when all of this is there at once, and how long it took.
fn written(messages: &[&[u8]], answers: bool) -> (Vec<Written>, Duration) {
    let printed = Printed::default();
    let terminal = Terminal {
        answers: answers.then(|| printed.clone()),
        ..Terminal::default()
    };
    let (queue, waiting) = mpsc::channel();
    let typed = Instant::now();
    for message in messages {
        queue.send((typed, message.to_vec())).unwrap();
    }
    drop(queue);
    Keys::new(terminal.clone(), || EDITS, printed)
        .run(&waiting)
        .unwrap();
    let got = terminal.got.lock().unwrap().clone();
    (got, typed.elapsed())
}

fn bytes(got: &[Written]) -> Vec<u8> {
    got.iter().flat_map(|(_, keys)| keys.clone()).collect()
}

#[test]
fn commands_with_an_interrupt_between_them_all_go_out_apart() {
    // As typed, one key a message, and pasted as one text.
    let text = b"a\rb\r\x03".repeat(8);
    let typed: Vec<&[u8]> = text.chunks(1).collect();
    for messages in [typed, vec![&text[..]]] {
        let (got, _) = written(&messages, true);
        assert_eq!(bytes(&got), text);
        for two in got.windows(2) {
            if two[0].1 == b"\x03" || two[1].1 == b"\x03" {
                assert!(two[1].0 - two[0].0 >= ANSWER_MIN);
            }
        }
    }
}

#[test]
fn commands_that_wait_for_too_long_are_left_out_whole() {
    let command: &[u8] = b"rm a b\r\x03";
    let text = [command.repeat(60), b"ls\r".to_vec()].concat();
    let typed: Vec<&[u8]> = text.chunks(1).collect();
    for messages in [typed, vec![&text[..]]] {
        let (got, took) = written(&messages, false);
        assert!(took < COMMANDS_MAX + 3 * ANSWER_MAX + AT_ONCE, "{took:?}");
        // The last Ctrl+C and what is behind it, apart from the rest.
        let last = got.iter().rposition(|(_, keys)| keys == b"\x03").unwrap();
        assert!(got[last].0 - got[last - 1].0 >= ANSWER_MAX);
        assert!(got[last + 1].0 - got[last].0 >= ANSWER_MAX);
        assert_eq!(bytes(&got[last + 1..]), b"ls\r");
        // Before it some of the commands, each as it was typed.
        let before = bytes(&got[..last]);
        let whole = before.len() / command.len();
        assert!((3..50).contains(&whole), "{whole}");
        let expected = command.repeat(whole + 1);
        assert!(
            before == expected[..before.len()]
                && [0, command.len() - 1].contains(&(before.len() % command.len())),
            "{:?}",
            String::from_utf8_lossy(&before)
        );
    }
}

#[test]
fn a_pasted_text_without_an_interrupt_is_never_left_out_or_held() {
    let paste = b"echo pasted\r".repeat(5_000);
    let (got, took) = written(&[&paste, &paste], false);
    assert_eq!(bytes(&got), paste.repeat(2));
    assert!(took < AT_ONCE);

    // Also between commands that are left out, before the last Ctrl+C.
    let pair: [&[u8]; 2] = [b"a", b"\r\x03"];
    let pile: Vec<&[u8]> = pair.repeat(40);
    let messages = [
        &pile[..],
        &[&paste],
        &pile,
        &[&paste],
        b"\x03ls\r".chunks(1).collect::<Vec<_>>().as_slice(),
    ]
    .concat();
    let (got, took) = written(&messages, false);
    let all = bytes(&got);
    let kept = all.windows(paste.len()).filter(|part| *part == paste);
    assert_eq!(kept.count(), 2);
    assert!(all.ends_with(&[&paste[..], b"\x03ls\r"].concat()));
    assert!(all.len() < messages.concat().len());
    assert!(took < 2 * COMMANDS_MAX + 6 * ANSWER_MAX + AT_ONCE);
}

#[test]
fn keys_that_pile_up_go_out_after_a_moment_and_the_last_ones_apart() {
    let text = b"x\x03".to_vec();
    // Held down, sent at once, and pasted as one text.
    let command = b"\x03ls\r".to_vec();
    let paste = [text.repeat(400), command.clone()].concat();
    let held = (vec![text.clone(); 200], 5, command.clone());
    let sent = (vec![text; 400], 0, command);
    let pasted = (vec![], 0, paste);
    for (messages, gap, end) in [held, sent, pasted] {
        for answers in [None, Some(Printed::default())] {
            let printed = answers.clone().unwrap_or_default();
            let terminal = Terminal {
                answers: answers.clone(),
                ..Terminal::default()
            };
            let mut keys = Keys::new(terminal.clone(), || EDITS, printed);
            let (queue, waiting) = mpsc::channel();
            let writer = std::thread::spawn(move || keys.run(&waiting));
            for message in &messages {
                queue.send((Instant::now(), message.clone())).unwrap();
                std::thread::sleep(Duration::from_millis(gap));
            }
            let typed = Instant::now();
            queue.send((typed, end.clone())).unwrap();
            drop(queue);
            writer.join().unwrap().unwrap();
            // One after another they would take 8 seconds and more.
            assert!(typed.elapsed() < PILE_MAX + 3 * ANSWER_MAX + AT_ONCE);
            let expected = [messages.concat(), end.clone()].concat();
            assert_eq!(terminal.bytes(), expected);
            let got = terminal.got.lock().unwrap().clone();
            let [.., (pile, _), (last, interrupt), (after, command)] = &got[..] else {
                panic!("{got:?}");
            };
            assert_eq!(interrupt, b"\x03");
            assert_eq!(command, b"ls\r");
            // Held down, the last one need not come behind a pile.
            let waited = if gap == 0 { ANSWER_MAX } else { ANSWER_MIN };
            assert!(*last - *pile >= waited);
            let apart = answers.map_or(ANSWER_MAX, |_| ANSWER_MIN);
            assert!(*after - *last >= apart);
        }
    }
}

#[test]
fn only_what_a_key_sends_counts_as_a_key() {
    let keys = [
        "a",
        "ñ",
        "日",
        "\r",
        "\t",
        "\x7f",
        "\x01", // characters
        "\x1b",
        "\x1bb",
        "\x1b\r",
        "\x1b\x7f",
        "\x1b[",
        "\x1bO",
        "\x1bñ", // Escape, Alt
        "\x1b[A",
        "\x1bOA",
        "\x1b[H",
        "\x1bOF",
        "\x1b[Z",
        "\x1b[1;5C",
        "\x1b[1;10D", // arrows
        "\x1b[3~",
        "\x1b[3;5~",
        "\x1bOP",
        "\x1b[15~",
        "\x1b[24;2~",
        "\x1b[1;2S", // others
    ];
    for key in keys {
        assert!(is_one_key(key.as_bytes()), "{key:?}");
    }
    let others = [
        "ls",
        "\x1bls\r",
        "\x1b\x1b[A",
        "\x1b[A\r",
        "\x1b[Als\r",
        "e\u{301}", // more than one
        "\x1b[1;1R",
        "\x1b[24;80R",
        "\x1b[0n",
        "\x1b[?1;2c",
        "\x1b[>0;1c",
        "\x1b[I",
        "\x1b[O", // answers
        "\x1b[?2004;1$y",
        "\x1b[8;24;80t",
        "\x1b[<0;1;1M",
        "\x1b]11;?\x07",
        "\x1bP1$r0m\x1b\\", // more
        "\x1b[200~",
        "\x1b[201~",
        "\x1b[200~a\x1b[201~", // pasted
    ];
    for other in others {
        assert!(!is_one_key(other.as_bytes()), "{other:?}");
    }
    assert!(!is_one_key(b"\xff\xfe"));
}

#[test]
fn an_answer_of_the_terminal_in_a_pile_is_kept() {
    let command = b"a\r\x03";
    let pile: Vec<&[u8]> = command.chunks(1).collect::<Vec<_>>().repeat(30);
    for answer in [&b"\x1b[24;80R"[..], b"\x1b[?1;2c", b"\x1bls\r"] {
        let messages = [&pile[..], &[answer], &pile, &[b"l", b"s", b"\r"]].concat();
        let (got, _) = written(&messages, false);
        let all = bytes(&got);
        let kept = all.windows(answer.len()).filter(|part| *part == answer);
        assert_eq!(kept.count(), 1);
        assert!(all.ends_with(b"\x03ls\r"));
        // The commands around it are left out as before.
        assert!(all.len() < messages.concat().len());
    }
}
