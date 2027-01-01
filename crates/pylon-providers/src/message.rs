//
// This source file is part of the Pylon open source project.
//
// Copyright (c) 2026-present Jaldis B.V.
//
// Licensed under the MIT OR Apache-2.0 license (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://opensource.org/licenses/MIT
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//

/// A single turn in a chat conversation — mirrors
/// `pylon.vector.models.base.Message` (`{"role": "system"|"user"|"assistant",
/// "content": "..."}`). Callers build a uniform list regardless of which
/// provider ends up handling it; `AnthropicProvider::chat` splits the
/// system-role message out itself, the same way the Python version does.
#[derive(Debug, Clone)]
pub struct Message {
    pub role: String,
    pub content: String,
}
