// Native decision models (TypeSafe's System One API) inside Rocinante.
//
// A decision model answers typed questions (choice, score, noul) about a
// state in one forward pass each: no token is generated. The model's GGUF
// says how ("<arch>.decision.type": openjev, lev, kev, nimble, laya or
// clef) and carries a "systemone" jinja template for the prompt.
//
// This is llama-server's implementation (tools/server/server-decision.cpp
// and send_decision() in server-context.cpp, same llama.cpp commit) without
// the HTTP server: the same prompts, the same places the scores are read,
// the same temperatures and confidence formulas, so a GGUF answers here as
// it would behind `llama-server`. One difference: a causal model reads the
// state of a request once and goes on from a copy of it for each question
// (see evaluate_shared), which moves its odds only by rounding (under 1e-3
// on kev). Images are not supported.
//
// The C surface: JSON in (a System One request body), JSON out (its
// response, or {"error": ..., "bad_request": bool}). Every entry point
// catches C++ exceptions; none may unwind into Rust.

#include "chat.h"
#include "common.h"
#include "jinja/runtime.h"
#include "jinja/value.h"
#include "llama.h"

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <map>
#include <memory>
#include <regex>
#include <stdexcept>
#include <string>
#include <vector>

namespace {

using json = common_json;

// llama_decision_order (src/llama-ext.h, a staging header that is not on
// the include path): what a joint (clef) head reads at each prompt token.
enum : int32_t {
    ORDER_NONE            = 0,
    ORDER_QUESTION_NOUL   = 1,
    ORDER_QUESTION_CHOICE = 2,
    ORDER_QUESTION_SCORE  = 3,
    ORDER_OPTION          = 4,
};

char * dup_cstr(const std::string & s) {
    char * out = static_cast<char *>(std::malloc(s.size() + 1));
    if (out == nullptr) {
        return nullptr;
    }
    std::memcpy(out, s.data(), s.size());
    out[s.size()] = '\0';
    return out;
}

char * error_out(const std::string & message, bool bad_request) {
    json j           = json::object();
    j["error"]       = message;
    j["bad_request"] = bad_request;
    return dup_cstr(j.dump_safe());
}

enum question_type {
    Q_CHOICE = 0,  // also the column a laya head reads
    Q_SCORE  = 1,
    Q_NOUL   = 2,
};

const char * question_type_name(question_type t) {
    switch (t) {
        case Q_CHOICE: return "choice";
        case Q_SCORE: return "score";
        case Q_NOUL: return "noul";
    }
    return "";
}

const char * family_name(common_decision_type t) {
    switch (t) {
        case COMMON_DECISION_TYPE_OPENJEV: return "openjev";
        case COMMON_DECISION_TYPE_LEV: return "lev";
        case COMMON_DECISION_TYPE_KEV: return "kev";
        case COMMON_DECISION_TYPE_NIMBLE: return "nimble";
        case COMMON_DECISION_TYPE_LAYA: return "laya";
        case COMMON_DECISION_TYPE_CLEF: return "clef";
        default: return "";
    }
}

// lev reads noul from a rating scale: 0 = certainly no, 8 = certainly yes
const size_t LEV_N_RATINGS = 9;

struct option_t {
    std::string key;
    json        description;  // null if not given
};

struct question_t {
    std::string           id;
    question_type         type = Q_CHOICE;
    json                  instructions;
    std::vector<option_t> options;  // in the order of the model outputs
};

// One prompt to evaluate and where to read its scores.
struct task_t {
    std::vector<llama_token> tokens;
    std::vector<llama_token> labels;   // logits of these tokens at the last prompt token
    std::vector<int32_t>     markers;  // embeddings[column] at these prompt positions
    int32_t                  column  = 0;
    int32_t                  pointer = -1;  // kev: dot product of q[pointer] and k[marker]
    std::vector<int32_t>     order;         // clef: one decision order per prompt token
    int32_t                  n_scores = 0;  // clef: the scores are the first n_scores rows

    bool need_embd() const { return !markers.empty() || !order.empty(); }

    int32_t pos_first() const {
        int32_t pos = pointer;
        for (const int32_t m : markers) {
            pos = pos < 0 ? m : std::min(pos, m);
        }
        return pos;
    }
};

std::string meta_str(const llama_model * model, const std::string & key) {
    char          buf[256];
    const int32_t n = llama_model_meta_val_str(model, key.c_str(), buf, sizeof(buf));
    return n < 0 ? "" : std::string(buf);
}

// replace text in all strings of a JSON value
json replace_text(const json & val, const std::string & search, const std::string & replace) {
    if (val.is_string()) {
        std::string str = val.get<std::string>();
        string_replace_all(str, search, replace);
        return str;
    }
    if (val.is_array()) {
        json out = json::array();
        for (const auto & item : val) {
            out.push_back(replace_text(item, search, replace));
        }
        return out;
    }
    if (val.is_object()) {
        json out = json::object();
        for (const auto & [key, item] : val.items()) {
            out[key] = replace_text(item, search, replace);
        }
        return out;
    }
    return val;
}

// sort the keys of all objects of a JSON value
json sort_keys(const json & val) {
    if (val.is_array()) {
        json out = json::array();
        for (const auto & item : val) {
            out.push_back(sort_keys(item));
        }
        return out;
    }
    if (val.is_object()) {
        std::map<std::string, json> sorted;
        for (const auto & [key, item] : val.items()) {
            sorted[key] = sort_keys(item);
        }
        json out = json::object();
        for (const auto & [key, item] : sorted) {
            out[key] = item;
        }
        return out;
    }
    return val;
}

// kev flattens a JSON value into text, the keys of an object kept as labels
std::string kev_render(const json & val, int indent = 0) {
    const std::string pad(2 * indent, ' ');
    if (val.is_null()) {
        return "";
    }
    if (val.is_string()) {
        return val.get<std::string>();
    }
    if (val.is_boolean()) {
        return val.get<bool>() ? "True" : "False";
    }
    if (val.is_array()) {
        std::string out;
        for (const auto & item : val) {
            const std::string text = kev_render(item, indent + 1);
            out += (out.empty() ? "" : "\n") + pad + "- " +
                   text.substr(std::min(text.size(), text.find_first_not_of(" \t\n\r")));
        }
        return out;
    }
    if (val.is_object()) {
        std::string out;
        for (const auto & [key, item] : val.items()) {
            const bool nested = item.is_object() || item.is_array();
            out += (out.empty() ? "" : "\n") + pad + key + (nested ? ":\n" : ": ") +
                   kev_render(item, nested ? indent + 1 : 0);
        }
        return out;
    }
    return val.dump();
}

// kev text input: special tokens written in the text must not be parsed as such
std::string kev_text(const json & val) {
    static const std::regex re_special("<\\|([A-Za-z0-9_]+)\\|>");
    return std::regex_replace(kev_render(val), re_special, "<\xC2\xA6$1\xC2\xA6>");
}

double confidence_choice(const std::vector<double> & probs) {
    if (probs.size() < 2) {
        return 1.0;
    }
    const double uniform = 1.0 / probs.size();
    const double p_max   = *std::max_element(probs.begin(), probs.end());
    return std::max(0.0, (p_max - uniform) / (1.0 - uniform));
}

double confidence_score(const std::vector<double> & probs) {
    if (probs.size() < 2) {
        return 1.0;
    }
    const size_t n    = probs.size();
    const size_t mode = std::max_element(probs.begin(), probs.end()) - probs.begin();
    double       dist = 0.0;
    double       dist_uniform = 0.0;
    for (size_t i = 0; i < n; i++) {
        dist += probs[i] * std::fabs((double) i - (double) mode);
        dist_uniform += std::fabs((double) i - (n - 1) / 2.0) / n;
    }
    return std::max(0.0, 1.0 - dist / dist_uniform);
}

// clef: text between the pieces of the prompt, and at the start of the span
// of a question or of an option
const std::string CLEF_MARKER        = "<<clef:";
const std::string CLEF_SEP           = "<<clef:sep>>";
const std::string CLEF_MARK_QUESTION = "<<clef:question>>";
const std::string CLEF_MARK_OPTION   = "<<clef:option>>";

std::string run_template(const common_chat_template & tmpl, const json & inp) {
    jinja::context ctx(tmpl.source());
    jinja::global_from_json(ctx, inp, false);
    jinja::runtime     runtime(ctx);
    const jinja::value results = runtime.execute(tmpl.prog);
    return jinja::runtime::gather_string_parts(results)->as_string().str();
}

}  // namespace

extern "C" {

struct rcn_decider {
    llama_model *        model = nullptr;
    const llama_vocab *  vocab = nullptr;
    llama_context *      ctx   = nullptr;
    uint32_t             n_ctx = 0;  // of ctx; grown to fit the longest prompt
    int32_t              n_threads = 1;
    common_decision_type type      = COMMON_DECISION_TYPE_NONE;
    std::unique_ptr<common_chat_template> tmpl;  // the "systemone" template

    bool embd = false;  // the scores come from the embeddings output

    std::map<std::string, float> temperatures;  // "<type>" or "<type>.<n_options bucket>"
    size_t                       n_options_max   = 0;
    bool                         noul_true_first = false;
    bool                         choice_sorted   = false;

    // OPENJEV, LEV, NIMBLE
    std::vector<llama_token> labels;
    std::vector<std::string> label_texts;

    // LAYA, KEV
    llama_token token_marker      = LLAMA_TOKEN_NULL;
    llama_token token_sep         = LLAMA_TOKEN_NULL;
    std::string text_marker;
    size_t      max_head_tokens   = 0;
    size_t      max_option_tokens = 48;

    // Causal families: the beginning that the prompts of the last request
    // shared (the state, mostly), kept in sequence 0 for the next one; each
    // prompt goes on from a copy of it in sequence 1.
    std::vector<llama_token> cached;

    // ---- setup (llama-server: server_decision_context::init) ----

    void init() {
        type = common_get_decision_type(model);
        if (type == COMMON_DECISION_TYPE_NONE) {
            throw std::invalid_argument("not a decision model (its GGUF has no <arch>.decision.type)");
        }
        const std::string prefix    = meta_str(model, "general.architecture") + ".decision.";
        const std::string type_name = meta_str(model, prefix + "type");
        vocab                       = llama_model_get_vocab(model);

        const char * tmpl_src = llama_model_chat_template(model, "systemone");
        if (tmpl_src == nullptr) {
            throw std::runtime_error("the decision model has no \"systemone\" template");
        }
        tmpl = std::make_unique<common_chat_template>(tmpl_src, "", "");

        const std::string prefix_temp = prefix + "temperature.";
        for (int32_t i = 0; i < llama_model_meta_count(model); i++) {
            char key[256];
            char val[64];
            if (llama_model_meta_key_by_index(model, i, key, sizeof(key)) < 0 ||
                !string_starts_with(key, prefix_temp)) {
                continue;
            }
            if (llama_model_meta_val_str_by_index(model, i, val, sizeof(val)) < 0) {
                continue;
            }
            const float temp = std::strtof(val, nullptr);
            if (temp <= 0.0f) {
                throw std::runtime_error(string_format("invalid decision temperature: %s = %s", key, val));
            }
            temperatures[key + prefix_temp.size()] = temp;
        }

        if (type == COMMON_DECISION_TYPE_OPENJEV) {
            const std::string letters = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
            for (const char c : letters) {
                const auto toks = common_tokenize(vocab, std::string(1, c), false, false);
                if (toks.size() != 1) {
                    throw std::runtime_error(string_format("decision label '%c' is not a single token", c));
                }
                labels.push_back(toks[0]);
            }
            n_options_max   = labels.size();
            noul_true_first = true;
        } else if (type == COMMON_DECISION_TYPE_LEV || type == COMMON_DECISION_TYPE_NIMBLE) {
            std::vector<std::string> codes;
            for (char a = 'A'; a <= 'Z'; a++) {
                codes.push_back(std::string(1, a));
            }
            for (char a = 'A'; a <= 'Z'; a++) {
                for (char b = 'A'; b <= 'Z'; b++) {
                    codes.push_back(std::string{ a, b });
                }
            }
            for (const auto & code : codes) {
                const auto toks = common_tokenize(vocab, code, false, false);
                if (toks.size() == 1 && labels.size() < 255) {
                    labels.push_back(toks[0]);
                    label_texts.push_back(code);
                }
            }
            n_options_max = labels.size();
        } else if (type == COMMON_DECISION_TYPE_KEV) {
            const auto toks = common_tokenize(vocab, "<|box_end|>", false, true);
            if (toks.size() != 1) {
                throw std::runtime_error("the decision model has no <|box_end|> token");
            }
            token_marker  = toks[0];
            n_options_max = 255;
        } else if (type == COMMON_DECISION_TYPE_LAYA) {
            token_marker = llama_vocab_mask(vocab);
            token_sep    = llama_vocab_sep(vocab);
            if (token_marker == LLAMA_TOKEN_NULL || token_sep == LLAMA_TOKEN_NULL) {
                throw std::runtime_error("the decision model has no mask or sep token");
            }
            text_marker     = common_token_to_piece(vocab, token_marker, true);
            max_head_tokens = std::strtoul(meta_str(model, prefix + "max_head_tokens").c_str(), nullptr, 10);
            if (max_head_tokens == 0) {
                throw std::runtime_error("the decision model has no valid max_head_tokens");
            }
            n_options_max = 255;
        } else if (type == COMMON_DECISION_TYPE_CLEF) {
            n_options_max   = 255;
            noul_true_first = true;
            choice_sorted   = true;
        } else {
            throw std::invalid_argument("unsupported decision model type: " + type_name);
        }
        embd = type == COMMON_DECISION_TYPE_LAYA || type == COMMON_DECISION_TYPE_KEV ||
               type == COMMON_DECISION_TYPE_CLEF;
    }

    bool can_share_prompt() const {
        return type == COMMON_DECISION_TYPE_OPENJEV || type == COMMON_DECISION_TYPE_LEV ||
               type == COMMON_DECISION_TYPE_KEV || type == COMMON_DECISION_TYPE_NIMBLE;
    }

    bool is_joint() const { return type == COMMON_DECISION_TYPE_CLEF; }

    // ---- request ----

    std::vector<question_t> parse_questions(const json & body) const {
        if (!body.is_object() || !body.contains("state") || body.at("state").is_null()) {
            throw std::invalid_argument("\"state\" must be provided");
        }
        if (body.contains("images") && !body.at("images").is_null() && !body.at("images").empty()) {
            throw std::invalid_argument("images are not supported by Rocinante's built-in decision models");
        }
        if (!body.contains("questions") || !body.at("questions").is_object() || body.at("questions").empty()) {
            throw std::invalid_argument("\"questions\" must be a non-empty object");
        }
        std::vector<question_t> questions;
        for (const auto & [id, q] : body.at("questions").items()) {
            auto err = [&id = id](const std::string & msg) {
                return std::invalid_argument("questions." + id + ": " + msg);
            };
            if (!q.is_object()) {
                throw err("must be an object");
            }
            if (!q.contains("instructions") || q.at("instructions").is_null()) {
                throw err("\"instructions\" must be provided");
            }
            question_t question;
            question.id           = id;
            question.instructions = q.at("instructions");

            const std::string type_str =
                q.contains("type") && q.at("type").is_string() ? q.at("type").get<std::string>() : "";
            const json criteria = q.contains("criteria") ? q.at("criteria") : json();

            if (type_str == "choice") {
                question.type = Q_CHOICE;
                if (!criteria.is_object() || criteria.empty()) {
                    throw err("\"criteria\" must be a non-empty object");
                }
                for (const auto & [key, description] : criteria.items()) {
                    question.options.push_back({ key, description });
                }
                if (choice_sorted) {
                    std::sort(question.options.begin(), question.options.end(),
                              [](const option_t & a, const option_t & b) { return a.key < b.key; });
                }
            } else if (type_str == "score") {
                question.type = Q_SCORE;
                if (!criteria.is_array() || criteria.size() < 2 || criteria.size() > 10) {
                    throw err("\"criteria\" must be an array of 2 to 10 levels");
                }
                for (size_t i = 0; i < criteria.size(); i++) {
                    question.options.push_back({ std::to_string(i), criteria.at(i) });
                }
            } else if (type_str == "noul") {
                question.type = Q_NOUL;
                if (!criteria.is_null() && !criteria.is_object()) {
                    throw err("\"criteria\" must be an object");
                }
                for (const char * key : { "false", "true" }) {
                    question.options.push_back(
                        { key, criteria.is_object() && criteria.contains(key) ? criteria.at(key) : json() });
                }
                if (noul_true_first) {
                    std::swap(question.options[0], question.options[1]);
                }
            } else {
                throw err("\"type\" must be one of: choice, score, noul");
            }
            if (question.options.size() > n_options_max) {
                throw err(string_format("too many options (%zu), this model supports at most %zu",
                                        question.options.size(), n_options_max));
            }
            questions.push_back(std::move(question));
        }
        return questions;
    }

    size_t n_variants(const question_t & q) const {
        // lev shows the options of a choice in 2 orders, to cancel the
        // preference for the first label
        if (type == COMMON_DECISION_TYPE_LEV && q.type == Q_CHOICE && q.options.size() > 1) {
            return 2;
        }
        return 1;
    }

    size_t n_outputs(const question_t & q) const {
        if (type == COMMON_DECISION_TYPE_LEV && q.type == Q_NOUL) {
            return LEV_N_RATINGS;
        }
        return q.options.size();
    }

    // ---- prompt ----

    json render_options(const question_t & q, size_t variant) const {
        const size_t n    = q.options.size();
        json         opts = json::array();
        for (size_t i = 0; i < n; i++) {
            const auto & opt = q.options[variant == 0 ? i : n - 1 - i];
            json option = json{
                { "key",         opt.key         },
                { "description", opt.description },
            };
            if (type == COMMON_DECISION_TYPE_KEV) {
                option["key"] = kev_text(opt.key);
                if (!opt.description.is_null()) {
                    option["description"] = kev_text(opt.description);
                }
            }
            if (!label_texts.empty()) {
                option["label"] = label_texts[i];
            }
            opts.push_back(option);
        }
        return opts;
    }

    std::string render(const json & state, const std::vector<question_t> & questions, const question_t & q,
                       size_t variant) const {
        json inp = json{
            { "id",           q.id                        },
            { "type",         question_type_name(q.type)  },
            { "instructions", q.instructions              },
            { "state",        state                       },
            { "options",      render_options(q, variant)  },
        };
        if (type == COMMON_DECISION_TYPE_NIMBLE) {
            json all = json::array();
            for (const auto & other : questions) {
                all.push_back(json{
                    { "id",           other.id                       },
                    { "type",         question_type_name(other.type) },
                    { "instructions", other.instructions             },
                    { "options",      render_options(other, 0)       },
                });
            }
            inp["questions"] = all;
        }
        if (type == COMMON_DECISION_TYPE_LEV) {
            inp = sort_keys(inp);
        }
        if (type == COMMON_DECISION_TYPE_KEV) {
            inp["state"]        = kev_text(state);
            inp["instructions"] = kev_text(q.instructions);
        }
        if (!text_marker.empty()) {
            inp = replace_text(inp, text_marker, " ");
        }
        inp["images"] = json::array();
        return run_template(*tmpl, inp);
    }

    task_t fill_task(const json & state, const std::vector<question_t> & questions, const question_t & q,
                     size_t variant) const {
        const std::string prompt = render(state, questions, q, variant);
        task_t            task;
        if (type == COMMON_DECISION_TYPE_OPENJEV || type == COMMON_DECISION_TYPE_LEV ||
            type == COMMON_DECISION_TYPE_NIMBLE) {
            task.labels.assign(labels.begin(), labels.begin() + n_outputs(q));
        }
        std::vector<llama_token> tokens = common_tokenize(vocab, prompt, false, true);
        if (type == COMMON_DECISION_TYPE_LAYA) {
            fill_task_laya(tokens, q, task);
        }
        if (type == COMMON_DECISION_TYPE_KEV) {
            for (size_t i = 0; i < tokens.size(); i++) {
                if (tokens[i] == token_marker) {
                    task.markers.push_back((int32_t) i);
                }
            }
            if (task.markers.size() != q.options.size()) {
                throw std::runtime_error("unexpected layout of the decision prompt");
            }
            task.pointer = (int32_t) tokens.size() - 1;
        }
        task.tokens = std::move(tokens);
        return task;
    }

    // [cls] question [sep] ([marker] option)* [sep] state [sep]; options and
    // question cut to fit max_head_tokens, the way the model was trained
    void fill_task_laya(std::vector<llama_token> & tokens, const question_t & q, task_t & task) const {
        const size_t         n_options = q.options.size();
        std::vector<size_t>  markers;
        for (size_t i = 0; i < tokens.size(); i++) {
            if (tokens[i] == token_marker) {
                markers.push_back(i);
            }
        }
        const auto invalid = std::runtime_error("unexpected layout of the decision prompt");
        if (markers.size() != n_options || markers[0] < 2 || tokens[markers[0] - 1] != token_sep ||
            tokens.back() != token_sep) {
            throw invalid;
        }
        const size_t head_end = markers[0] - 1;
        const size_t opts_end = std::find(tokens.begin() + markers.back(), tokens.end(), token_sep) - tokens.begin();
        if (opts_end + 1 >= tokens.size()) {
            throw invalid;
        }
        std::vector<std::vector<llama_token>> options;
        size_t                                n_options_tokens = 0;
        auto                                  set_max          = [&](size_t n_max) {
            n_options_tokens = 0;
            for (auto & opt : options) {
                opt.resize(std::min(opt.size(), n_max));
                n_options_tokens += opt.size();
            }
        };
        for (size_t i = 0; i < n_options; i++) {
            const size_t end = i + 1 < n_options ? markers[i + 1] : opts_end;
            options.emplace_back(tokens.begin() + markers[i], tokens.begin() + end);
        }
        set_max(max_option_tokens + 1);
        if (n_options_tokens + 16 > max_head_tokens) {
            set_max(std::max((size_t) 4, (max_head_tokens - std::min(max_head_tokens, (size_t) 16)) / n_options));
        }
        const size_t n_question_max = std::max((size_t) 8, max_head_tokens - std::min(max_head_tokens, n_options_tokens));

        std::vector<llama_token> out;
        out.push_back(tokens[0]);
        out.insert(out.end(), tokens.begin() + 1, tokens.begin() + std::min(head_end, 1 + n_question_max));
        out.push_back(token_sep);
        for (const auto & opt : options) {
            task.markers.push_back((int32_t) out.size());
            out.insert(out.end(), opt.begin(), opt.end());
        }
        out.insert(out.end(), tokens.begin() + opts_end, tokens.end());
        tokens      = std::move(out);
        task.column = q.type;
    }

    task_t fill_task_joint(const json & state, const std::vector<question_t> & questions) const {
        json inp_questions = json::array();
        for (const auto & q : questions) {
            json options = json::array();
            for (const auto & opt : q.options) {
                options.push_back(json{
                    { "key",         opt.key         },
                    { "description", opt.description },
                });
            }
            inp_questions.push_back(json{
                { "id",           q.id                       },
                { "type",         question_type_name(q.type) },
                { "instructions", q.instructions             },
                { "options",      options                    },
            });
        }
        json inp = json{
            { "state",     state         },
            { "questions", inp_questions },
        };
        inp                  = replace_text(sort_keys(inp), CLEF_MARKER, "<<clef ");
        inp["images"]        = json::array();
        inp["sep"]           = CLEF_SEP;
        inp["mark_question"] = CLEF_MARK_QUESTION;
        inp["mark_option"]   = CLEF_MARK_OPTION;
        const std::string prompt = run_template(*tmpl, inp);

        const auto invalid = std::runtime_error("unexpected layout of the decision prompt");
        task_t     task;
        size_t     i_question = 0;
        // the model was trained with the pieces tokenized one by one
        for (std::string piece : string_split(prompt, CLEF_SEP)) {
            int32_t order = ORDER_NONE;
            if (string_starts_with(piece, CLEF_MARK_QUESTION)) {
                piece = piece.substr(CLEF_MARK_QUESTION.size());
                if (i_question >= questions.size()) {
                    throw invalid;
                }
                switch (questions[i_question++].type) {
                    case Q_NOUL: order = ORDER_QUESTION_NOUL; break;
                    case Q_CHOICE: order = ORDER_QUESTION_CHOICE; break;
                    case Q_SCORE: order = ORDER_QUESTION_SCORE; break;
                }
            } else if (string_starts_with(piece, CLEF_MARK_OPTION)) {
                piece = piece.substr(CLEF_MARK_OPTION.size());
                order = ORDER_OPTION;
                task.n_scores++;
            }
            const auto piece_tokens = common_tokenize(vocab, piece, false, true);
            if (order != ORDER_NONE && piece_tokens.empty()) {
                throw std::invalid_argument("the instructions and the options of a question must not be empty");
            }
            task.tokens.insert(task.tokens.end(), piece_tokens.begin(), piece_tokens.end());
            task.order.resize(task.tokens.size(), order);
        }
        size_t n_options = 0;
        for (const auto & q : questions) {
            n_options += q.options.size();
        }
        if (i_question != questions.size() || (size_t) task.n_scores != n_options) {
            throw invalid;
        }
        return task;
    }

    // ---- evaluation (llama-server: send_decision) ----

    // A context of at least `n_tokens`, all of them in one batch: the
    // outputs a decision reads must come from one batch, and a non-causal
    // model sees a whole prompt at once.
    void ensure_ctx(size_t n_tokens) {
        if (ctx != nullptr && n_ctx >= n_tokens) {
            return;
        }
        const int32_t train = llama_model_n_ctx_train(model);
        if (train > 0 && n_tokens > (size_t) train) {
            throw std::invalid_argument(string_format(
                "the question and its state take %zu tokens, more than this model's context of %d", n_tokens, train));
        }
        uint32_t n = 512;
        while (n < n_tokens) {
            n *= 2;
        }
        if (train > 0) {
            n = std::min(n, (uint32_t) train);
        }
        if (ctx != nullptr) {
            llama_free(ctx);
            ctx = nullptr;
            cached.clear();
        }
        llama_context_params cp = llama_context_default_params();
        cp.n_ctx                = n;
        cp.n_batch              = n;
        cp.n_ubatch             = n;
        cp.n_seq_max            = can_share_prompt() ? 2 : 1;
        cp.kv_unified           = true;  // sequence 1 shares the K/V of the beginning
        cp.n_threads            = n_threads;
        cp.n_threads_batch      = n_threads;
        cp.no_perf              = true;
        if (embd) {
            cp.embeddings   = true;
            cp.pooling_type = LLAMA_POOLING_TYPE_NONE;
        }
        ctx = llama_init_from_model(model, cp);
        if (ctx == nullptr) {
            throw std::runtime_error(string_format(
                "llama.cpp could not create a context of %u tokens for the decision model (not enough memory?)", n));
        }
        n_ctx = n;
    }

    void decode(common_batch & batch) {
        const int32_t rc = llama_process(ctx, LLAMA_PROCESS_TYPE_DECODE, batch.get());
        if (rc != 0) {
            llama_memory_t mem = llama_get_memory(ctx);
            if (mem != nullptr) {
                llama_memory_clear(mem, true);
            }
            cached.clear();
            throw std::runtime_error(string_format("llama.cpp failed to evaluate the decision prompt (%d)", rc));
        }
    }

    // The scores of a prompt whose tokens from position `pos0` on were the
    // last batch.
    std::vector<float> read_scores(const task_t & task, int32_t pos0) const {
        const int32_t      n = (int32_t) task.tokens.size();
        std::vector<float> scores;
        if (!task.labels.empty()) {
            const float * logits = llama_get_logits_ith(ctx, n - 1 - pos0);
            if (logits == nullptr) {
                throw std::runtime_error("failed to get logits");
            }
            const int32_t n_vocab = llama_vocab_n_tokens(vocab);
            for (const llama_token label : task.labels) {
                if (label < 0 || label >= n_vocab) {
                    throw std::runtime_error("decision label outside the vocabulary");
                }
                scores.push_back(logits[label]);
            }
            return scores;
        }

        // every decoded token is an output
        auto get_embd = [&](int32_t pos) -> const float * {
            return pos >= pos0 && pos < n ? llama_get_embeddings_ith(ctx, pos - pos0) : nullptr;
        };
        for (int32_t i = 0; i < task.n_scores; i++) {
            const float * e = i < n - pos0 ? llama_get_embeddings_ith(ctx, i) : nullptr;
            if (e == nullptr) {
                throw std::runtime_error("failed to get embeddings");
            }
            scores.push_back(e[0]);
        }
        const int32_t n_embd_out = llama_model_n_embd_out(model);
        const int32_t n_pointer  = n_embd_out / 2;
        const float * embd_q     = task.pointer >= 0 ? get_embd(task.pointer) : nullptr;
        if (task.column < 0 || task.column >= n_embd_out) {
            throw std::runtime_error("the decision head has fewer outputs than question types");
        }
        for (const int32_t marker : task.markers) {
            const float * e = get_embd(marker);
            if (e == nullptr || (task.pointer >= 0 && embd_q == nullptr)) {
                throw std::runtime_error("failed to get embeddings");
            }
            if (task.pointer < 0) {
                scores.push_back(e[task.column]);
                continue;
            }
            float dot = 0.0f;
            for (int32_t i = 0; i < n_pointer; i++) {
                dot += embd_q[i] * e[n_pointer + i];
            }
            scores.push_back(dot / sqrtf((float) n_pointer));
        }
        return scores;
    }

    // Causal families. The prompts of a request begin alike (the state comes
    // first), so the beginning is decoded once, into sequence 0, and kept for
    // the next request; each prompt then goes on from a copy of it in
    // sequence 1, so only its own part (the question) is decoded. Every
    // position a score is read at is after the beginning. `probe` is a prompt
    // of the same state and another question: what the prompts share with it
    // is the beginning, however many there are (a recurrent state can't be
    // cut back, so one question's own text must not be in sequence 0 when
    // the next request asks another about the same state).
    std::vector<std::vector<float>> evaluate_shared(const std::vector<task_t> & tasks, const task_t & probe) {
        size_t p = tasks[0].tokens.size();
        for (size_t at = 0; at <= tasks.size(); at++) {
            const task_t & t = at < tasks.size() ? tasks[at] : probe;
            size_t         k = 0;
            while (k < p && k < t.tokens.size() && t.tokens[k] == tasks[0].tokens[k]) {
                k++;
            }
            p = std::min(k, t.tokens.size() - 1);
            if (at < tasks.size() && t.pos_first() >= 0) {
                p = std::min(p, (size_t) t.pos_first());
            }
        }
        const std::vector<llama_token> prefix(tasks[0].tokens.begin(), tasks[0].tokens.begin() + p);

        size_t n_max = 0;
        for (const task_t & t : tasks) {
            n_max = std::max(n_max, t.tokens.size());
        }
        ensure_ctx(n_max);
        llama_memory_t mem = llama_get_memory(ctx);
        if (mem == nullptr) {
            throw std::runtime_error("the decision model has no memory to share the prompt in");
        }

        // sequence 0: the beginning, kept from the last request as far as it
        // matches (a recurrent state can only be kept whole)
        llama_memory_seq_rm(mem, 1, -1, -1);
        size_t keep = 0;
        while (keep < cached.size() && keep < p && cached[keep] == prefix[keep]) {
            keep++;
        }
        if (keep < cached.size() && !llama_memory_seq_rm(mem, 0, (llama_pos) keep, -1)) {
            llama_memory_clear(mem, true);
            keep = 0;
        }
        cached.resize(keep);
        if (keep < p) {
            common_batch batch(ctx);
            for (size_t i = keep; i < p; i++) {
                batch.add(prefix[i], (llama_pos) i, 0, false);
            }
            decode(batch);
            cached = prefix;
        }

        std::vector<std::vector<float>> scores;
        for (const task_t & task : tasks) {
            const bool   all = task.need_embd();
            common_batch batch(ctx);
            llama_memory_seq_cp(mem, 0, 1, -1, -1);
            for (size_t i = p; i < task.tokens.size(); i++) {
                batch.add(task.tokens[i], (llama_pos) i, 1, all || i + 1 == task.tokens.size());
            }
            decode(batch);
            scores.push_back(read_scores(task, (int32_t) p));
            llama_memory_seq_rm(mem, 1, -1, -1);
        }
        return scores;
    }

    // Families that see a whole prompt at once (laya, clef): one prompt in a
    // batch. (Several prompts in one batch, each its own sequence, are no
    // faster for laya, and its answers move by a few hundredths.)
    std::vector<std::vector<float>> evaluate_each(const std::vector<task_t> & tasks) {
        size_t n_max = 0;
        for (const task_t & t : tasks) {
            n_max = std::max(n_max, t.tokens.size());
        }
        ensure_ctx(n_max);
        llama_memory_t                  mem = llama_get_memory(ctx);
        std::vector<std::vector<float>> scores;
        for (const task_t & task : tasks) {
            if (mem != nullptr) {
                llama_memory_clear(mem, true);
            }
            const bool   all = task.need_embd();
            common_batch batch(ctx);
            for (size_t i = 0; i < task.tokens.size(); i++) {
                const int32_t idx = batch.add(task.tokens[i], (llama_pos) i, 0, all || i + 1 == task.tokens.size());
                if (!task.order.empty()) {
                    batch.tokens[idx].decision_order = task.order[i];
                }
            }
            decode(batch);
            scores.push_back(read_scores(task, 0));
        }
        return scores;
    }

    std::vector<std::vector<float>> evaluate(const std::vector<task_t> & tasks, const task_t * probe = nullptr) {
        for (const task_t & t : tasks) {
            if (t.tokens.empty()) {
                throw std::runtime_error("the decision prompt is empty");
            }
        }
        if (can_share_prompt()) {
            return evaluate_shared(tasks, probe != nullptr && !probe->tokens.empty() ? *probe : tasks[0]);
        }
        return evaluate_each(tasks);
    }

    // The first question with other instructions: a prompt that shares
    // only the state's part with the others.
    task_t probe_task(const json & state, const std::vector<question_t> & questions) const {
        question_t other   = questions[0];
        other.instructions = other.instructions == json("0") ? json("1") : json("0");
        return fill_task(state, questions, other, 0);
    }

    // ---- answer ----

    float get_temperature(const question_t & q) const {
        const size_t      n         = q.options.size();
        const std::string type_name = question_type_name(q.type);
        std::string       bucket;
        if (type == COMMON_DECISION_TYPE_LEV) {
            bucket = n <= 8 ? "small" : n <= 26 ? "mid" : "large";
        } else {
            bucket = n <= 2 ? "2" : n <= 5 ? "3_5" : n <= 10 ? "6_10" : "11";
        }
        for (const auto & name : { type_name + "." + bucket, type_name }) {
            const auto it = temperatures.find(name);
            if (it != temperatures.end()) {
                return it->second;
            }
        }
        return 1.0f;
    }

    json format_answer(const question_t & q, const std::vector<std::vector<float>> & scores) const {
        const size_t n = n_outputs(q);
        if (scores.size() != n_variants(q)) {
            throw std::runtime_error("decision result does not match the number of variants");
        }
        const float         temperature = get_temperature(q);
        std::vector<double> probs(n, 0.0);
        for (size_t v = 0; v < scores.size(); v++) {
            const auto & s = scores[v];
            if (s.size() != n) {
                throw std::runtime_error("decision result does not match the number of options");
            }
            if (std::any_of(s.begin(), s.end(), [](float x) { return std::isnan(x); })) {
                throw std::runtime_error("the model could not evaluate the decision");
            }
            const float         score_max = *std::max_element(s.begin(), s.end());
            std::vector<double> p(n);
            double              sum = 0.0;
            for (size_t i = 0; i < n; i++) {
                p[i] = std::exp((double) (s[i] - score_max) / temperature);
                sum += p[i];
            }
            for (size_t i = 0; i < n; i++) {
                probs[v == 0 ? i : n - 1 - i] += p[i] / sum / scores.size();
            }
        }

        json answer = json{
            { "type", question_type_name(q.type) }
        };
        if (q.type == Q_NOUL) {
            if (type == COMMON_DECISION_TYPE_LEV) {
                double expected = 0.0;
                for (size_t i = 0; i < n; i++) {
                    expected += probs[i] * i / (n - 1);
                }
                answer["noul"] = expected;
                return answer;
            }
            for (size_t i = 0; i < n; i++) {
                if (q.options[i].key == "true") {
                    answer["noul"] = probs[i];
                }
            }
            return answer;
        }
        json probabilities = json::object();
        for (size_t i = 0; i < n; i++) {
            probabilities[q.options[i].key] = probs[i];
        }
        if (q.type == Q_CHOICE) {
            const size_t best       = std::max_element(probs.begin(), probs.end()) - probs.begin();
            answer["choice"]        = q.options[best].key;
            answer["probabilities"] = probabilities;
            answer["confidence"]    = confidence_choice(probs);
        } else {
            double expected = 0.0;
            json   legend   = json::object();
            for (size_t i = 0; i < n; i++) {
                expected += i * probs[i];
                legend[q.options[i].key] = q.options[i].description;
            }
            answer["score"]         = expected;
            answer["legend"]        = legend;
            answer["probabilities"] = probabilities;
            answer["confidence"]    = confidence_score(probs);
        }
        return answer;
    }

    // ---- one request (llama-server: post_systemone) ----

    json run(const json & body) {
        const auto  questions = parse_questions(body);
        const json  state     = body.at("state");
        json        answers   = json::object();
        int64_t     n_tokens  = 0;
        if (is_joint()) {
            const task_t task   = fill_task_joint(state, questions);
            const auto   scores = evaluate({ task })[0];
            n_tokens            = (int64_t) task.tokens.size();
            size_t at           = 0;
            for (const auto & q : questions) {
                if (at + q.options.size() > scores.size()) {
                    throw std::runtime_error("decision result does not match the number of options");
                }
                std::vector<std::vector<float>> one;
                one.emplace_back(scores.begin() + at, scores.begin() + at + q.options.size());
                at += q.options.size();
                answers[q.id] = format_answer(q, one);
            }
        } else {
            // every prompt of the request (a question, or one of its
            // variants), evaluated together
            std::vector<task_t> tasks;
            for (const auto & q : questions) {
                for (size_t v = 0; v < n_variants(q); v++) {
                    tasks.push_back(fill_task(state, questions, q, v));
                    n_tokens += (int64_t) tasks.back().tokens.size();
                }
            }
            const task_t probe  = can_share_prompt() ? probe_task(state, questions) : task_t();
            auto         scores = evaluate(tasks, &probe);
            size_t       at     = 0;
            for (const auto & q : questions) {
                const size_t                    n = n_variants(q);
                std::vector<std::vector<float>> mine(std::make_move_iterator(scores.begin() + at),
                                                     std::make_move_iterator(scores.begin() + at + n));
                at += n;
                answers[q.id] = format_answer(q, mine);
            }
        }
        json usage            = json::object();
        usage["input_tokens"] = n_tokens;
        usage["output_tokens"] = 0;
        json out              = json::object();
        out["answers"]        = answers;
        out["usage"]          = usage;
        return out;
    }
};

rcn_decider * rcn_decider_load(const char * path, int32_t n_gpu_layers, int32_t n_threads, char ** err) {
    auto fail = [&](const std::string & message) -> rcn_decider * {
        if (err != nullptr) {
            *err = dup_cstr(message);
        }
        return nullptr;
    };
    try {
        // Cheap check first: the metadata says whether this is a decision
        // model before any weights are read.
        const common_decision_type t = common_get_decision_type(std::string(path));
        if (t == COMMON_DECISION_TYPE_NONE) {
            return fail(std::string(path) + " is not a decision model (its GGUF has no <arch>.decision.type)");
        }
        llama_model_params mp = llama_model_default_params();
        mp.n_gpu_layers       = n_gpu_layers;
        llama_model * model   = llama_model_load_from_file(path, mp);
        if (model == nullptr) {
            return fail(std::string("llama.cpp could not load ") + path +
                        " (not a GGUF file, an unsupported architecture, or not enough memory)");
        }
        auto * d      = new rcn_decider;
        d->model      = model;
        d->n_threads  = std::max(1, n_threads);
        try {
            d->init();
        } catch (const std::exception & e) {
            llama_model_free(model);
            delete d;
            return fail(std::string(path) + ": " + e.what());
        }
        return d;
    } catch (const std::exception & e) {
        return fail(std::string("loading the decision model failed: ") + e.what());
    } catch (...) {
        return fail("loading the decision model failed");
    }
}

void rcn_decider_free(rcn_decider * d) {
    if (d == nullptr) {
        return;
    }
    if (d->ctx != nullptr) {
        llama_free(d->ctx);
    }
    d->tmpl.reset();
    llama_model_free(d->model);
    delete d;
}

// common_decision_type of a GGUF, from its metadata (the weights are not
// read): 0 = not a decision model, 1..6 = a supported family, 7 = unknown
// (an unsupported family, or the file is unreadable), -1 = failure.
int32_t rcn_decision_type_of(const char * path) {
    try {
        return (int32_t) common_get_decision_type(std::string(path));
    } catch (...) {
        return -1;
    }
}

// "laya", "kev", …
char * rcn_decider_family(const rcn_decider * d) {
    return dup_cstr(family_name(d->type));
}

// request: a System One body ({"state": ..., "questions": {...}}).
// Returns {"answers": ..., "usage": ...} or {"error": ..., "bad_request": bool}.
char * rcn_decider_run(rcn_decider * d, const char * request_json) {
    try {
        const json body = json::parse(request_json);
        return dup_cstr(d->run(body).dump_safe());
    } catch (const std::invalid_argument & e) {
        return error_out(e.what(), true);
    } catch (const std::exception & e) {
        return error_out(e.what(), false);
    } catch (...) {
        return error_out("the decision failed", false);
    }
}

}  // extern "C"
