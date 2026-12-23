//! Which models there are, and which one is chosen.

use std::fmt;

use anyhow::Context as _;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    ask::{self, AskError, CancelFlag, Servers},
    keys::Keys,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    /// The `claude` program, with the user's own login.
    Claude,
    OpenRouter,
    /// Any server on this Mac that talks like OpenAI's.
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Price {
    /// Part of the user's Claude plan.
    Plan,
    Free,
    /// In dollars for a million tokens, which is how people compare them.
    Paid {
        input: f64,
        output: f64,
        /// Something else costs money too: a request, a search, an image.
        extras: bool,
    },
    Unknown,
}

impl Price {
    /// Whether a model with this price may be used without asking first.
    pub fn is_safe(self) -> bool {
        matches!(self, Self::Plan | Self::Free)
    }
}

impl fmt::Display for Price {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plan => f.write_str("part of your Claude plan"),
            Self::Free => f.write_str("free"),
            Self::Paid {
                input,
                output,
                extras,
            } => {
                let (input, output) = (Dollars(*input), Dollars(*output));
                write!(f, "{input} in and {output} out per million tokens")?;
                if *extras {
                    f.write_str(", plus extras")?;
                }
                Ok(())
            }
            Self::Unknown => f.write_str("price not known"),
        }
    }
}

/// Two decimals, or more when it would otherwise look like less than it is.
struct Dollars(f64);

impl fmt::Display for Dollars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rounded = format!("{:.2}", self.0);
        let exact = format!("{:.4}", self.0);
        if exact.strip_suffix("00") == Some(&rounded) {
            write!(f, "${rounded}")
        } else {
            write!(f, "${}", exact.trim_end_matches('0'))
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    /// What the provider calls it.
    pub id: String,
    /// What people call it.
    pub name: String,
    pub provider: Provider,
    pub price: Price,
}

/// The models of the `claude` program. These short names always mean the newest
/// of their kind, so the list doesn't go stale.
pub fn claude() -> Vec<Model> {
    [
        ("opus", "Claude Opus"),
        ("sonnet", "Claude Sonnet"),
        ("haiku", "Claude Haiku"),
    ]
    .map(|(id, name)| Model {
        id: id.into(),
        name: name.into(),
        provider: Provider::Claude,
        price: Price::Plan,
    })
    .into()
}

/// Asks a provider which models it has.
pub fn list(
    provider: Provider,
    servers: &Servers,
    keys: &dyn Keys,
    cancel: &CancelFlag,
) -> Result<Vec<Model>, AskError> {
    let parse = match provider {
        Provider::Claude => return Ok(claude()),
        Provider::OpenRouter => parse_openrouter,
        Provider::Local => parse_local,
    };
    let answer = ask::get_models(provider, servers, keys, cancel)?;
    parse(&answer).map_err(|_| AskError::ServerDown {
        provider,
        said: "Its list of models can't be read.".into(),
    })
}

#[derive(Deserialize)]
struct Listing<T> {
    // Ollama says null when no model is installed.
    data: Option<Vec<T>>,
}

#[derive(Deserialize)]
struct Remote {
    id: String,
    name: Option<String>,
    #[serde(default)]
    pricing: Map<String, Value>,
    #[serde(default)]
    architecture: Architecture,
}

#[derive(Deserialize, Default)]
struct Architecture {
    output_modalities: Option<Vec<String>>,
}

/// Reads OpenRouter's answer to `GET /api/v1/models`.
pub fn parse_openrouter(json: &str) -> anyhow::Result<Vec<Model>> {
    let listing: Listing<Remote> = serde_json::from_str(json).context("not a list of models")?;
    let writes_text = |m: &Remote| {
        let kinds = m.architecture.output_modalities.as_ref();
        kinds.is_none_or(|kinds| kinds.iter().any(|k| k == "text"))
    };
    let models = listing.data.context("no list of models")?;
    Ok(models
        .into_iter()
        .filter(writes_text)
        .map(|m| Model {
            price: price(&m.pricing),
            // Its price is told beside it.
            name: match m.name {
                Some(name) => name.trim_end_matches("(free)").trim_end().into(),
                None => m.id.clone(),
            },
            id: m.id,
            provider: Provider::OpenRouter,
        })
        .collect())
}

#[derive(Deserialize)]
struct Installed {
    id: String,
}

/// Reads a local server's answer to `GET /v1/models`.
pub fn parse_local(json: &str) -> anyhow::Result<Vec<Model>> {
    let listing: Listing<Installed> = serde_json::from_str(json).context("not a list of models")?;
    Ok(listing
        .data
        .unwrap_or_default()
        .into_iter()
        // These turn text into numbers and can't answer anything.
        .filter(|m| !m.id.contains("embed"))
        .map(|m| Model {
            // Ollama lists models that run on its own servers next to the local ones.
            price: if m.id.ends_with("-cloud") || m.id.ends_with(":cloud") {
                Price::Unknown
            } else {
                Price::Free
            },
            name: m.id.clone(),
            id: m.id,
            provider: Provider::Local,
        })
        .collect())
}

/// Free only when every price is there and zero. Anything that can't be read
/// makes it unknown rather than free.
fn price(pricing: &Map<String, Value>) -> Price {
    let per_token = |key: &str| pricing.get(key).and_then(amount);
    let (Some(input), Some(output)) = (per_token("prompt"), per_token("completion")) else {
        return Price::Unknown;
    };
    let others = pricing
        .iter()
        .filter(|(key, _)| *key != "prompt" && *key != "completion")
        .map(|(_, value)| costs(value))
        .collect::<Option<Vec<_>>>();
    let extras = match others {
        Some(costs) => costs.contains(&true),
        None if input == 0.0 && output == 0.0 => return Price::Unknown,
        None => true,
    };
    if input == 0.0 && output == 0.0 && !extras {
        return Price::Free;
    }
    Price::Paid {
        input: input * 1e6,
        output: output * 1e6,
        extras,
    }
}

/// Whether there is a price above zero in here. Some models have a list of other
/// prices for long questions. `None` when it can't be read.
fn costs(value: &Value) -> Option<bool> {
    let all = match value {
        Value::Array(items) => items.iter().map(costs).collect::<Option<Vec<_>>>()?,
        Value::Object(fields) => fields
            .iter()
            // From how many tokens on a price counts, not a price.
            .filter(|(key, _)| *key != "min_prompt_tokens")
            .map(|(_, value)| costs(value))
            .collect::<Option<Vec<_>>>()?,
        value => return amount(value).map(|amount| amount > 0.0),
    };
    Some(all.contains(&true))
}

/// OpenRouter uses -1 for "depends on the model it ends up with".
fn amount(value: &Value) -> Option<f64> {
    let amount = match value {
        Value::String(text) => text.trim().parse().ok()?,
        value => value.as_f64()?,
    };
    (amount.is_finite() && amount >= 0.0).then_some(amount)
}

/// The next model to offer after these failed, the latest failure last. Never
/// one that costs money or might. When [`AskError::blames_provider`] says so,
/// `failed` should hold all of that provider's models.
pub fn next_after<'a>(failed: &[Model], models: &'a [Model]) -> Option<&'a Model> {
    let same = |a: &Model, b: &Model| a.provider == b.provider && a.id == b.id;
    let start = failed
        .last()
        .and_then(|last| models.iter().position(|m| same(m, last)))
        .map_or(0, |at| at + 1);
    let (before, after) = models.split_at(start);
    after
        .iter()
        .chain(before)
        .find(|m| m.price.is_safe() && !failed.iter().any(|f| same(m, f)))
}

/// The model in use. The only way to have a paid one here is
/// [`CostsMoney::accept`].
#[derive(Debug, Clone, PartialEq)]
pub struct Chosen(Model);

impl Chosen {
    pub fn model(&self) -> &Model {
        &self.0
    }
}

/// Picks a model, unless it costs money or might.
pub fn choose(model: Model) -> Result<Chosen, CostsMoney> {
    if model.price.is_safe() {
        Ok(Chosen(model))
    } else {
        Err(CostsMoney {
            price: model.price,
            model,
        })
    }
}

/// The user has to see the price and say yes first.
#[derive(Debug, Clone, PartialEq)]
pub struct CostsMoney {
    model: Model,
    price: Price,
}

impl CostsMoney {
    pub fn price(&self) -> Price {
        self.price
    }

    /// Call this only when the user has said yes to [`Self::price`].
    pub fn accept(self) -> Chosen {
        Chosen(self.model)
    }
}

impl fmt::Display for CostsMoney {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} costs money: {}.", self.model.name, self.price)
    }
}

impl std::error::Error for CostsMoney {}

#[cfg(test)]
mod tests {
    use super::*;

    fn openrouter() -> Vec<Model> {
        parse_openrouter(include_str!("../tests/files/openrouter-models.json")).unwrap()
    }

    fn model(id: &str, price: Price) -> Model {
        Model {
            id: id.into(),
            name: id.into(),
            provider: Provider::OpenRouter,
            price,
        }
    }

    const PAID: Price = Price::Paid {
        input: 1.0,
        output: 2.0,
        extras: false,
    };

    #[test]
    fn a_model_is_free_only_when_every_price_is_zero() {
        let found: Vec<_> = openrouter()
            .into_iter()
            .map(|m| (m.id, m.price.to_string()))
            .collect();
        let expected = [
            ("big/writer", "$3.00 in and $15.00 out per million tokens"),
            ("small/writer:free", "free"),
            ("tiny/writer", "$0.0375 in and $0.15 out per million tokens"),
            (
                "sly/per-request",
                "$0.00 in and $0.00 out per million tokens, plus extras",
            ),
            (
                "sly/long-questions",
                "$0.00 in and $0.00 out per million tokens, plus extras",
            ),
            ("router/auto", "price not known"),
            ("odd/no-price", "price not known"),
            ("odd/half-a-price", "price not known"),
            ("odd/strange-price", "price not known"),
        ];
        assert_eq!(found.len(), expected.len(), "the image model is left out");
        for ((id, price), expected) in found.iter().zip(expected) {
            assert_eq!((id.as_str(), price.as_str()), expected);
        }
    }

    #[test]
    fn local_models_are_free_unless_they_run_elsewhere() {
        let json = r#"{"object":"list","data":[
            {"id":"qwen3:8b","object":"model","owned_by":"library"},
            {"id":"nomic-embed-text:latest","object":"model"},
            {"id":"gpt-oss:120b-cloud","object":"model"}]}"#;
        let models = parse_local(json).unwrap();
        let found: Vec<_> = models.iter().map(|m| (m.id.as_str(), m.price)).collect();
        assert_eq!(
            found,
            [
                ("qwen3:8b", Price::Free),
                ("gpt-oss:120b-cloud", Price::Unknown)
            ]
        );
        assert_eq!(parse_local(r#"{"data":null}"#).unwrap(), []);
        assert!(parse_local("<html>").is_err());
        assert!(parse_openrouter(r#"{"error":{}}"#).is_err());
    }

    #[test]
    fn the_next_model_never_costs_money() {
        let models = [
            model("a", Price::Free),
            model("b", PAID),
            model("c", Price::Unknown),
            model("d", Price::Plan),
            model("e", PAID),
        ];
        let next = |failed: &[Model]| next_after(failed, &models).map(|m| m.id.as_str());
        assert_eq!(next(&[]), Some("a"));
        assert_eq!(next(&models[..1]), Some("d"));
        assert_eq!(next(&models[3..4]), Some("a"), "starts over at the end");
        assert_eq!(next(&models[4..]), Some("a"));
        assert_eq!(next(&[models[0].clone(), models[3].clone()]), None);
        assert_eq!(next(&[model("gone", PAID)]), Some("a"));
        for failed in openrouter() {
            let models = openrouter();
            let next = next_after(std::slice::from_ref(&failed), &models);
            assert!(next.is_none_or(|m| m.price == Price::Free));
        }
    }

    #[test]
    fn a_paid_model_needs_a_yes_to_its_price() {
        assert!(choose(model("a", Price::Free)).is_ok());
        for price in [PAID, Price::Unknown] {
            let refused = choose(model("b", price)).unwrap_err();
            assert_eq!(refused.price(), price);
            assert!(refused.to_string().contains(&price.to_string()));
            assert_eq!(refused.accept().model().id, "b");
        }
    }

    #[test]
    fn claude_is_part_of_the_plan() {
        assert!(claude().iter().all(|m| m.price == Price::Plan));
    }
}
