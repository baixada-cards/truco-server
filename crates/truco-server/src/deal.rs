use rand::{rngs::StdRng, seq::SliceRandom, SeedableRng};
use truco_engine::{Card, HandStart, Hands, Player, Rank, Suit, Turnup};

pub(crate) fn random_hand_start(rng: &mut StdRng) -> HandStart {
    let mut deck = full_deck_faces();
    deck.shuffle(rng);

    let turnup_face = deck[6];
    let turnup = Turnup {
        rank: turnup_face.0,
        suit: turnup_face.1,
    };

    let zero = cards_with_generated_ids(0, vec![deck[0], deck[1], deck[2]], &turnup);
    let one = cards_with_generated_ids(1, vec![deck[3], deck[4], deck[5]], &turnup);

    HandStart {
        turnup,
        hands: Hands {
            zero: zero.into(),
            one: one.into(),
        },
    }
}

/// Like [`random_hand_start`], but the turnup is forced to the given rank
/// (uniform over its suits; hands dealt uniformly from the rest). Dev tooling
/// only: makes the locally shipped study turn-up class reproducible between
/// hands.
pub(crate) fn random_hand_start_with_vira(rng: &mut StdRng, vira_rank: Rank) -> HandStart {
    let mut deck = full_deck_faces();
    deck.shuffle(rng);
    let turnup_index = deck
        .iter()
        .position(|(rank, _)| *rank == vira_rank)
        .expect("every rank has four copies in the deck");
    let turnup_face = deck.remove(turnup_index);
    let turnup = Turnup {
        rank: turnup_face.0,
        suit: turnup_face.1,
    };

    let zero = cards_with_generated_ids(0, vec![deck[0], deck[1], deck[2]], &turnup);
    let one = cards_with_generated_ids(1, vec![deck[3], deck[4], deck[5]], &turnup);

    HandStart {
        turnup,
        hands: Hands {
            zero: zero.into(),
            one: one.into(),
        },
    }
}

pub(crate) fn full_deck_faces() -> Vec<(Rank, Suit)> {
    let ranks = [
        Rank::Four,
        Rank::Five,
        Rank::Six,
        Rank::Seven,
        Rank::Queen,
        Rank::Jack,
        Rank::King,
        Rank::Ace,
        Rank::Two,
        Rank::Three,
    ];
    let suits = [Suit::Diamonds, Suit::Spades, Suit::Hearts, Suit::Clubs];
    let mut deck = Vec::new();
    for rank in ranks {
        for suit in suits {
            deck.push((rank, suit));
        }
    }
    deck
}

pub(crate) fn cards_with_generated_ids(
    player: Player,
    mut cards: Vec<(Rank, Suit)>,
    turnup: &Turnup,
) -> Vec<Card> {
    cards.sort_by_key(|(rank, suit)| strength_key(*rank, *suit, turnup));
    cards
        .into_iter()
        .enumerate()
        .map(|(index, (rank, suit))| Card {
            id: format!("p{player}c{index}").into(),
            rank,
            suit,
        })
        .collect()
}

pub(crate) fn strength_key(rank: Rank, suit: Suit, turnup: &Turnup) -> u8 {
    if rank == turnup.rank.next_for_manilha() {
        10 + suit.manilha_strength() as u8
    } else {
        rank.index() as u8
    }
}

/// Stable stream IDs keep the same game seed reproducible across releases.
/// Changing an ID changes the deals or bot decisions in existing replays.
#[repr(u64)]
pub(crate) enum GameStream {
    StudyDeal = 0x5EED_0001,
    Deal = 0xD3A1_C001,
    RandomBot = 0xB07_0001,
    SimpleBot = 0xB07_0002,
    HeuristicBot = 0xB07_0003,
}

pub(crate) fn seeded_rng(seed: Option<u64>, stream: GameStream) -> StdRng {
    let derived = seed.unwrap_or_else(rand::random::<u64>) ^ stream as u64;
    let mut bytes = [0_u8; 32];
    bytes[..8].copy_from_slice(&derived.to_le_bytes());
    StdRng::from_seed(bytes)
}

pub(crate) fn other_player(player: Player) -> Player {
    match player {
        0 => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::RngCore;

    #[test]
    fn game_streams_preserve_replay_sequences() {
        for (stream, legacy_id) in [
            (GameStream::StudyDeal, 0x5EED_0001_u64),
            (GameStream::Deal, 0xD3A1_C001_u64),
            (GameStream::RandomBot, 0xB07_0001_u64),
            (GameStream::SimpleBot, 0xB07_0002_u64),
            (GameStream::HeuristicBot, 0xB07_0003_u64),
        ] {
            let mut bytes = [0; 32];
            bytes[..8].copy_from_slice(&(42 ^ legacy_id).to_le_bytes());
            let mut previous = StdRng::from_seed(bytes);
            let mut current = seeded_rng(Some(42), stream);
            for _ in 0..16 {
                assert_eq!(current.next_u64(), previous.next_u64());
            }
        }
    }
}
