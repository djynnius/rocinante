//! The English voices replies can be read in, picked from Gradium's Phonon
//! voice catalog (`gradium/phonon-voices`), pinned to one revision. Each voice is
//! a 256 KB embedding, downloaded the first time it is chosen into
//! `~/.rocinante/voice/phonon-voices/` and checked against its SHA-256 hash.
//! Generated from the catalog's `voices.jsonl`; descriptions shortened.

use crate::models::ModelFile;

/// One voice in the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Voice {
    pub name: &'static str,
    pub description: &'static str,
    pub file: ModelFile,
}

/// The name of the voice that ships with the Phonon model itself.
pub const DEFAULT: &str = "default";

/// Where catalog voices are kept, under `~/.rocinante/voice/`.
pub const DIR: &str = "phonon-voices";

/// The voice `name` names, in any case (`maeve` finds `Maeve`).
pub fn find(name: &str) -> Option<&'static Voice> {
    let name = name.trim();
    VOICES.iter().find(|v| v.name.eq_ignore_ascii_case(name))
}

pub const VOICES: &[Voice] = &[
    Voice {
        name: "Zoey",
        description: "Playful, upbeat and Gen Z energy voice with a standard American accent.",
        file: ModelFile {
            file: "phonon-voices/NbpkqMVS3CJeq2j8.safetensors",
            url: "https://huggingface.co/gradium/phonon-voices/resolve/da6c9ec0d47be8df5c87c730a3aa97187f3229c3/voices/NbpkqMVS3CJeq2j8.safetensors",
            sha256: "97c7f8c253413574406ab80dd23f49c3ebb2517163b00a9bf86b9c4cf43e7e23",
            bytes: 256_136,
        },
    },
    Voice {
        name: "Easton",
        description: "Punchy and close in, with crisp consonant attack that cuts through a music bed and…",
        file: ModelFile {
            file: "phonon-voices/LMDIYE0Oa377Qh6Z.safetensors",
            url: "https://huggingface.co/gradium/phonon-voices/resolve/da6c9ec0d47be8df5c87c730a3aa97187f3229c3/voices/LMDIYE0Oa377Qh6Z.safetensors",
            sha256: "45c582673cb20edb04ddcca2b5a8865ddfb0a82599efadb269021e87d20fbdd4",
            bytes: 256_136,
        },
    },
    Voice {
        name: "Maeve",
        description: "A sparky, attentive British English adult voice that gets to the point with a smile.",
        file: ModelFile {
            file: "phonon-voices/6PWnV0Nq4wu7RVBT.safetensors",
            url: "https://huggingface.co/gradium/phonon-voices/resolve/da6c9ec0d47be8df5c87c730a3aa97187f3229c3/voices/6PWnV0Nq4wu7RVBT.safetensors",
            sha256: "56494ee67d533ad227ff0dfd0b1c13ff5aa91f1ad6e596e66c2986ba3005e844",
            bytes: 256_136,
        },
    },
    Voice {
        name: "Alfie",
        description: "Punchy and forward, with crisp consonant attack and a pitch that lifts across a line…",
        file: ModelFile {
            file: "phonon-voices/X6NceqF285Gr04gb.safetensors",
            url: "https://huggingface.co/gradium/phonon-voices/resolve/da6c9ec0d47be8df5c87c730a3aa97187f3229c3/voices/X6NceqF285Gr04gb.safetensors",
            sha256: "4de75497fff3030168e8aa6dca23ffeb332b1bc8c25d0bf3507ceadac953ae9c",
            bytes: 256_136,
        },
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_found_in_any_case() {
        let mut names: Vec<String> = VOICES.iter().map(|v| v.name.to_lowercase()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), VOICES.len());
        assert_eq!(find("maeve").map(|v| v.name), Some("Maeve"));
        assert_eq!(find(" ZOEY ").map(|v| v.name), Some("Zoey"));
        assert!(find("Miles").is_none(), "only the four offered");
        let names: Vec<&str> = VOICES.iter().map(|v| v.name).collect();
        assert_eq!(names, ["Zoey", "Easton", "Maeve", "Alfie"]);
    }

    #[test]
    fn every_voice_is_pinned() {
        for v in VOICES {
            assert_eq!(v.file.sha256.len(), 64, "{}", v.name);
            assert!(v.file.url.contains("/resolve/da6c9ec0"), "{}", v.name);
            assert!(v.file.file.starts_with("phonon-voices/"), "{}", v.name);
        }
    }
}
